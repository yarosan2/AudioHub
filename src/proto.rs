//! Протокол Google Cast v2: минимальный protobuf (только нужные поля) и фрейминг.
//! Порт Proto и CastFramer из Chromecast.swift.
//!
//! CastMessage (protobuf): 1 protocol_version, 2 source_id, 3 destination_id,
//! 4 namespace, 5 payload_type, 6 payload_utf8.
//! Каждый фрейм на проводе: 4 байта длины (big-endian) + тело protobuf.

use std::collections::HashMap;

/// Cast v2 ограничивает сообщения 64 КиБ (kMaxMessageSize в cast_channel Chromium).
pub const MAX_FRAME_SIZE: usize = 65_536;

pub fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v & 0x7F) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Поле с varint-значением (wire type 0).
pub fn varint_field(out: &mut Vec<u8>, n: u64, v: u64) {
    write_varint(out, n << 3);
    write_varint(out, v);
}

/// Поле со строкой (wire type 2): ключ, длина, байты.
pub fn string_field(out: &mut Vec<u8>, n: u64, s: &str) {
    write_varint(out, n << 3 | 2);
    write_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// Сообщения CastMessage: source/destination/namespace/payload.
pub struct CastMessage {
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload_utf8: String,
}

/// Собирает тело CastMessage (без 4 байт длины).
pub fn cast_message(source: &str, destination: &str, namespace: &str, payload_utf8: &str) -> Vec<u8> {
    let mut msg = Vec::new();
    varint_field(&mut msg, 1, 0); // protocol_version = CASTV2_1_0
    string_field(&mut msg, 2, source);
    string_field(&mut msg, 3, destination);
    string_field(&mut msg, 4, namespace);
    varint_field(&mut msg, 5, 0); // payload_type = STRING
    string_field(&mut msg, 6, payload_utf8);
    msg
}

/// Добавляет 4-байтовый заголовок длины (big-endian) к телу.
pub fn frame(body: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(4 + body.len());
    f.extend_from_slice(&(body.len() as u32).to_be_bytes());
    f.extend_from_slice(body);
    return f;
}

fn read_varint(d: &[u8], i: &mut usize) -> Option<u64> {
    let mut r: u64 = 0;
    for n in 0..10 {
        if *i >= d.len() {
            return None; // обрезано
        }
        let b = d[*i];
        *i += 1;
        if n == 9 && b > 0x01 {
            return None; // переполнение 64 бит
        }
        r |= (b as u64 & 0x7F) << (7 * n);
        if b < 0x80 {
            return Some(r);
        }
    }
    None // больше 10 байт
}

/// Decodes length-delimited поля protobuf как UTF-8 строки по номеру поля.
/// Malformed вход → None (никогда не паникует): varint длиннее 10 байт, длины вне
/// сообщения, обрезанные поля, номер поля 0, wire types кроме 0/1/2/5.
pub fn decode_strings(d: &[u8]) -> Option<HashMap<u32, String>> {
    let mut out: HashMap<u32, String> = HashMap::new();
    let mut i = 0usize;
    while i < d.len() {
        let key = read_varint(d, &mut i)?;
        let field_number = key >> 3;
        if field_number < 1 || field_number > 536_870_911 {
            return None; // 2^29 - 1
        }
        match key & 7 {
            0 => {
                read_varint(d, &mut i)?;
            }
            1 => {
                if d.len() - i < 8 {
                    return None;
                }
                i += 8;
            }
            2 => {
                let len = read_varint(d, &mut i)?;
                let len = len as usize;
                if len > d.len() - i {
                    return None;
                }
                // Невалидный UTF-8 — поле пропускаем (как в оригинале).
                if let Ok(s) = String::from_utf8(d[i..i + len].to_vec()) {
                    out.insert(field_number as u32, s);
                }
                i += len;
            }
            5 => {
                if d.len() - i < 4 {
                    return None;
                }
                i += 4;
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Распаковывает тело CastMessage. None — повреждённое сообщение.
pub fn parse_message(body: &[u8]) -> Option<CastMessage> {
    let fields = decode_strings(body)?;
    Some(CastMessage {
        source_id: fields.get(&2)?.clone(),
        destination_id: fields.get(&3)?.clone(),
        namespace: fields.get(&4)?.clone(),
        payload_utf8: fields.get(&6)?.clone(),
    })
}

/// Режет поток байт Cast на фреймы: 4 байта длины (big-endian) + тело.
/// Длину проверяет сразу по заголовку, до буферизации тела — противник не может
/// заставить нас накапливать неограниченные данные.
pub struct CastFramer {
    buffer: Vec<u8>,
}

#[derive(Debug)]
pub enum FrameError {
    TooLarge(usize),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds {}", MAX_FRAME_SIZE),
        }
    }
}

impl std::error::Error for FrameError {}

impl CastFramer {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        self.buffer.extend_from_slice(data);
        let mut frames: Vec<Vec<u8>> = Vec::new();
        while self.buffer.len() >= 4 {
            let len = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]) as usize;
            if len > MAX_FRAME_SIZE {
                self.buffer.clear();
                return Err(FrameError::TooLarge(len));
            }
            if self.buffer.len() < 4 + len {
                break;
            }
            frames.push(self.buffer[4..4 + len].to_vec());
            self.buffer.drain(0..4 + len);
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_known_values() {
        let mut v = Vec::new();
        write_varint(&mut v, 0);
        write_varint(&mut v, 1);
        write_varint(&mut v, 127);
        write_varint(&mut v, 128);
        write_varint(&mut v, 300);
        assert_eq!(v, vec![0, 1, 127, 0x80, 0x01, 0xAC, 0x02]);
    }

    #[test]
    fn cast_message_roundtrip() {
        let body = cast_message(
            "sender-0",
            "receiver-0",
            NS_HEARTBEAT_TEST,
            r#"{"type":"PING"}"#,
        );
        let m = parse_message(&body).expect("roundtrip");
        assert_eq!(m.source_id, "sender-0");
        assert_eq!(m.destination_id, "receiver-0");
        assert_eq!(m.namespace, NS_HEARTBEAT_TEST);
        assert_eq!(m.payload_utf8, r#"{"type":"PING"}"#);
    }

    const NS_HEARTBEAT_TEST: &str = "urn:x-cast:com.google.cast.tp.heartbeat";

    #[test]
    fn decode_strings_skips_fixed_fields() {
        let mut d = Vec::new();
        varint_field(&mut d, 1, 0); // protocol_version
        varint_field(&mut d, 5, 0); // payload_type
        string_field(&mut d, 6, "hello");
        let fields = decode_strings(&d).expect("ok");
        assert_eq!(fields.get(&6).unwrap(), "hello");
        assert!(!fields.contains_key(&1));
    }

    #[test]
    fn decode_strings_malformed() {
        // Обрезанный varint
        assert!(decode_strings(&[0x80]).is_none());
        // ДлинаBeyond сообщения
        let mut d = Vec::new();
        string_field(&mut d, 2, "abcd");
        d[1] = 0x7F; // завышенная длина
        assert!(decode_strings(&d).is_none());
        // wire type 7 — недопустимый
        assert!(decode_strings(&[0x3F]).is_none()); // key = 7 → field 0
        // Номер поля 0
        assert!(decode_strings(&[0x00]).is_none());
    }

    #[test]
    fn framer_splits_frames_across_feeds() {
        let mut f = CastFramer::new();
        let body = cast_message("sender-0", "receiver-0", "ns", "{}");
        let full = frame(&body);
        // Кормим по одному байту — должен собрать один фрейм.
        let mut got: Vec<Vec<u8>> = Vec::new();
        for b in &full {
            got.extend(f.feed(&[*b]).unwrap());
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], body);
        // Пустой фид — ничего.
        assert!(f.feed(&[]).unwrap().is_empty());
    }

    #[test]
    fn framer_too_large_clears_buffer() {
        let mut f = CastFramer::new();
        let mut data = vec![0xFF; 8];
        data[0..4].copy_from_slice(&100_000u32.to_be_bytes()); // > 65536
        assert!(matches!(f.feed(&data), Err(FrameError::TooLarge(100_000))));
        assert!(f.feed(&[0, 0, 0, 2]).unwrap().is_empty()); // буфер очищен
    }
}