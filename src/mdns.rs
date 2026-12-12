//! mDNS (Bonjour) поиск колонок: AirPlay (_raop._tcp) и Google Cast (_googlecast._tcp).
//! Порт AirPlayDiscovery (AirPlay.swift) и CastDiscovery (Chromecast.swift).
//! На macOS работал через NWBrowser; здесь — крейт mdns-sd (то же, что использует
//! dns-sd: multicast 224.0.0.251:5353, запрос SRV/TXT/A-записей).

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};

/// Одно найденное сервис-объявление до разбора имён под конкретный протокол.
#[derive(Clone, Debug)]
pub struct FoundService {
    pub fullname: String,
    /// Имя экземпляра без службы и без экранирования (RFC 6763).
    pub instance: String,
    pub host: String,
    pub port: u16,
    pub addresses: Vec<Ipv4Addr>,
    /// TXT-записи, запрошенные вызывающим кодом.
    pub txt: HashMap<String, String>,
}

/// Имя компьютера (для фильтрации «не стримить в себя»).
fn local_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Разэкранирует имя экземпляра из полного имени службы.
/// В fullname точки и обратные слэши внутри имени экземпляра записаны как "\." и "\\".
fn unescape_instance(fullname: &str, service_domain: &str) -> String {
    let inst = fullname.strip_suffix(service_domain).unwrap_or(fullname);
    // Точка-разделитель между именем экземпляра и службой.
    let inst = inst.strip_suffix('.').unwrap_or(inst);
    let mut out = String::with_capacity(inst.len());
    let mut chars = inst.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Имя AirPlay-колонки из имени экземпляра: «MAC@Name» -> Name (как в AirPlay.swift).
fn airplay_display_name(instance: &str) -> String {
    match instance.split_once('@') {
        Some((_, name)) => name.to_string(),
        None => instance.to_string(),
    }
}

/// Имя и модель Cast-колонки из TXT (как в Chromecast.swift): fn, md.
fn cast_name_and_model(txt: &HashMap<String, String>) -> (String, String) {
    let name = txt.get("fn").cloned().unwrap_or_else(|| "Chromecast".to_string());
    let model = txt.get("md").cloned().unwrap_or_default();
    (name, model)
}

/// Блокирующий поиск: слушает mDNS `seconds` секунд и возвращает уникальные сервисы.
fn browse(service_domain: &str, seconds: u64, txt_keys: &[&str]) -> Vec<FoundService> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("mDNS daemon: {e}");
            return Vec::new();
        }
    };
    let rx = match daemon.browse(service_domain) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("mDNS browse {service_domain}: {e}");
            let _ = daemon.shutdown();
            return Vec::new();
        }
    };
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut found: Vec<FoundService> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(s)) => {
                if seen.insert(s.fullname.clone()) {
                    let mut txt = HashMap::new();
                    for key in txt_keys {
                        if let Some(v) = s.get_property_val_str(key) {
                            txt.insert(key.to_string(), v.to_string());
                        }
                    }
                    found.push(FoundService {
                        fullname: s.fullname.clone(),
                        instance: unescape_instance(&s.fullname, service_domain),
                        host: s.get_hostname().to_string(),
                        port: s.get_port(),
                        addresses: s.get_addresses_v4().into_iter().collect(),
                        txt,
                    });
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.shutdown();
    found
}

/// AirPlay (RAOP) приёмники. Имена «MAC@Name», фильтр собственного имени (как в оригинале).
#[derive(Clone, Debug)]
pub struct AirPlayDevice {
    pub name: String,
    pub addresses: Vec<Ipv4Addr>,
    pub port: u16,
    /// TXT-ключ "et" (шифрование/аутентификация): пустая строка, если колонка его не даёт.
    pub et: String,
}

pub fn scan_airplay(seconds: u64) -> Vec<AirPlayDevice> {
    let me = local_name().to_lowercase();
    let mut out: Vec<AirPlayDevice> = Vec::new();
    for s in browse("_raop._tcp.local.", seconds, &["et"]) {
        let name = airplay_display_name(&s.instance);
        if name.is_empty() || name.to_lowercase() == me {
            continue;
        }
        if let Some(d) = out.iter_mut().find(|d| d.name == name) {
            for a in &s.addresses {
                if !d.addresses.contains(a) {
                    d.addresses.push(*a);
                }
            }
        } else {
            out.push(AirPlayDevice {
                name,
                addresses: s.addresses,
                port: s.port,
                et: s.txt.get("et").cloned().unwrap_or_default(),
            });
        }
    }
    out
}

/// Google Cast колонки. Имя из TXT "fn" (по умолчанию "Chromecast"), модель из "md".
#[derive(Clone, Debug)]
pub struct CastDevice {
    pub name: String,
    pub model: String,
    pub addresses: Vec<Ipv4Addr>,
    pub port: u16,
}

pub fn scan_cast(seconds: u64) -> Vec<CastDevice> {
    let mut out: Vec<CastDevice> = Vec::new();
    for s in browse("_googlecast._tcp.local.", seconds, &["fn", "md"]) {
        let (name, model) = cast_name_and_model(&s.txt);
        if let Some(d) = out.iter_mut().find(|d| d.name == name) {
            for a in &s.addresses {
                if !d.addresses.contains(a) {
                    d.addresses.push(*a);
                }
            }
        } else {
            out.push(CastDevice {
                name,
                model,
                addresses: s.addresses,
                port: s.port,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_plain_name() {
        assert_eq!(
            unescape_instance("Kitchen._raop._tcp.local.", "_raop._tcp.local."),
            "Kitchen"
        );
    }

    #[test]
    fn unescape_dots_and_backslash() {
        // "L.A.R.A" записан как "L\.A\.R\.A", обратный слэш — как "\\".
        assert_eq!(
            unescape_instance("L\\.A\\.R\\.A._raop._tcp.local.", "_raop._tcp.local."),
            "L.A.R.A"
        );
        assert_eq!(
            unescape_instance("back\\\\slash._raop._tcp.local.", "_raop._tcp.local."),
            "back\\slash"
        );
    }

    #[test]
    fn airplay_name_after_at() {
        assert_eq!(airplay_display_name("AA:BB:CC:DD:EE:FF@Living Room"), "Living Room");
        // Несколько @ — берём всё после первого (как split(maxSplits:1).last).
        assert_eq!(airplay_display_name("AA@Home@Office"), "Home@Office");
        // Без @ — всё имя целиком.
        assert_eq!(airplay_display_name("Kitchen"), "Kitchen");
    }

    #[test]
    fn cast_defaults() {
        let empty = HashMap::new();
        assert_eq!(cast_name_and_model(&empty), ("Chromecast".to_string(), String::new()));
        let mut txt = HashMap::new();
        txt.insert("fn".to_string(), "Кухня".to_string());
        txt.insert("md".to_string(), "Chromecast Audio".to_string());
        assert_eq!(cast_name_and_model(&txt), ("Кухня".to_string(), "Chromecast Audio".to_string()));
    }
}