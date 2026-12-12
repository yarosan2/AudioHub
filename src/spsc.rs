//! Lock-free кольцо single-producer / single-consumer.
//! Порт SPSCRing.swift.
//!
//! Поток реального времени (аудио) — единственный производитель, сетевой поток —
//! единственный потребитель. Ни одна сторона не ждёт другую и не выделяет память:
//! хранилище выделяется заранее, позиции — 64-битные счётчики, которые только растут
//! (чтобы переполнились, нужны миллионы лет при 48 кГц). Производитель публикует
//! данные записью `write` с release-порядком, потребитель читает с acquire; и наоборот
//! для `read`.
//!
//! Когда кольцо полно, производитель отбрасывает *новые* сэмплы (позицию потребителя
//! не двигает) и считает их в `dropped`.

use std::sync::atomic::{AtomicI64, Ordering};

pub struct SpscRing<T: Copy> {
    capacity: usize,
    mask: u64,
    storage: *mut T,
    // Отдельные атомарные счётчики (на разных кэш-линиях не критично, но позиции
    // только растут, поэтому u64 без переполнения на практике).
    write_pos: AtomicI64,
    read_pos: AtomicI64,
    dropped_count: AtomicI64,
}

// Отправляется между потоками: производитель и потребитель живут в разных потоках.
// Безопасность: write может вызываться только из одного потока, read — только из
// другого; storage читатель и писатель не пересекаются по индексам.
unsafe impl<T: Copy + Send> Send for SpscRing<T> {}
unsafe impl<T: Copy + Send> Sync for SpscRing<T> {}

impl<T: Copy> SpscRing<T> {
    /// `minimum_capacity` округляется вверх до степени двойки.
    pub fn new(minimum_capacity: usize, zero: T) -> Self {
        let mut c = 1usize;
        while c < minimum_capacity {
            c <<= 1;
        }
        let mut v: Vec<T> = vec![zero; c];
        let storage = v.as_mut_ptr();
        std::mem::forget(v); // память остаётся нашей; освобождается в Drop
        Self {
            capacity: c,
            mask: (c - 1) as u64,
            storage,
            write_pos: AtomicI64::new(0),
            read_pos: AtomicI64::new(0),
            dropped_count: AtomicI64::new(0),
        }
    }

    /// Сэмплы, отброшенные потому, что потребитель отстал (счётчик стороны производителя).
    pub fn dropped(&self) -> i64 {
        self.dropped_count.load(Ordering::Relaxed)
    }

    /// Элементы, готовые для чтения.
    pub fn available_to_read(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        (w - r) as usize
    }

    // Сторона производителя (real-time safe): только один поток пишет.

    /// Копирует до `src.len()` элементов; возвращает сколько влезло.
    pub fn write(&self, src: &[T]) -> usize {
        let w = self.write_pos.load(Ordering::Relaxed); // только мы его пишем
        let r = self.read_pos.load(Ordering::Acquire); // прогресс потребителя
        let free = self.capacity as i64 - (w - r);
        let n = (src.len() as i64).min(free).max(0) as usize;
        if n > 0 {
            let start = (w as u64) & self.mask;
            let first = n.min(self.capacity - start as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr(), self.storage.add(start as usize), first);
                if n > first {
                    std::ptr::copy_nonoverlapping(src.as_ptr().add(first), self.storage, n - first);
                }
            }
            self.write_pos.store(w + n as i64, Ordering::Release); // публикуем после копии
        }
        if n < src.len() {
            self.dropped_count.fetch_add((src.len() - n) as i64, Ordering::Relaxed);
        }
        n
    }

    // Сторона потребителя: только один поток читает.

    /// Копирует до `dst.len()` элементов; возвращает сколько прочитано.
    pub fn read(&self, dst: &mut [T]) -> usize {
        let r = self.read_pos.load(Ordering::Relaxed); // только мы его пишем
        let w = self.write_pos.load(Ordering::Acquire); // опубликованные данные производителя
        let n = (dst.len() as i64).min(w - r).max(0) as usize;
        if n > 0 {
            let start = (r as u64) & self.mask;
            let first = n.min(self.capacity - start as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(self.storage.add(start as usize), dst.as_mut_ptr(), first);
                if n > first {
                    std::ptr::copy_nonoverlapping(self.storage, dst.as_mut_ptr().add(first), n - first);
                }
            }
            self.read_pos.store(r + n as i64, Ordering::Release); // освобождаем место после копии
        }
        n
    }

    /// Со стороны потребителя: выбросить всё, что сейчас в буфере.
    pub fn discard_all(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }
}

impl<T: Copy> Drop for SpscRing<T> {
    fn drop(&mut self) {
        unsafe {
            // Восстанавливаем Vec, чтобы корректно освободить память.
            drop(Vec::from_raw_parts(self.storage, self.capacity, self.capacity));
        }
    }
}

/// Double, публикуемый одним потоком и читаемый другими, без блокировок
/// (хранится как битовый шаблон).
pub struct AtomicF64(AtomicI64);

impl AtomicF64 {
    pub fn new(v: f64) -> Self {
        Self(AtomicI64::new(v.to_bits() as i64))
    }
    pub fn value(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Acquire) as u64)
    }
    pub fn set(&self, v: f64) {
        self.0.store(v.to_bits() as i64, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_roundtrip() {
        let r: SpscRing<i16> = SpscRing::new(8, 0);
        let src: Vec<i16> = (0..5).collect();
        assert_eq!(r.write(&src), 5);
        let mut dst = [0i16; 5];
        assert_eq!(r.read(&mut dst), 5);
        assert_eq!(dst, src.as_slice());
    }

    #[test]
    fn full_ring_drops_new_samples() {
        // capacidade округляется до 8 (степень двойки >= 4)
        let r: SpscRing<i16> = SpscRing::new(8, 0);
        let src: Vec<i16> = (0..10).collect(); // capacity 8 → влезет 8, отбросит 2
        assert_eq!(r.write(&src), 8);
        assert_eq!(r.dropped(), 2);
        let mut dst = [0i16; 8];
        assert_eq!(r.read(&mut dst), 8);
        assert_eq!(dst, src[..8]);
    }

    #[test]
    fn wraparound() {
        let r: SpscRing<i16> = SpscRing::new(4, 0);
        // Заполняем и опустошаем несколько раз, чтобы позиции ушли за ёмкость.
        for round in 0..3 {
            let src: Vec<i16> = (0..4).map(|i| (round * 4 + i) as i16).collect();
            assert_eq!(r.write(&src), 4);
            let mut dst = [0i16; 4];
            assert_eq!(r.read(&mut dst), 4);
            assert_eq!(dst, src.as_slice());
        }
    }

    #[test]
    fn discard_all_clears() {
        let r: SpscRing<i16> = SpscRing::new(4, 0);
        r.write(&[1, 2, 3]);
        assert_eq!(r.available_to_read(), 3);
        r.discard_all();
        assert_eq!(r.available_to_read(), 0);
        let mut dst = [0i16; 3];
        assert_eq!(r.read(&mut dst), 0);
    }

    #[test]
    fn atomic_f64_roundtrip() {
        let a = AtomicF64::new(0.0);
        assert_eq!(a.value(), 0.0);
        a.set(48_000.0);
        assert_eq!(a.value(), 48_000.0);
    }
}
