//! Настройки значка в трее: %APPDATA%\AudioHub\settings.json.
//! Маршрут запоминается и восстанавливается при следующем запуске (как в оригинале).

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// None — весь звук компьютера; Some(exe) — приложение по имени exe.
    pub app: Option<String>,
    /// Колонки: «airplay:Имя» / «cast:Имя», порядок — L, R.
    pub speakers: Vec<String>,
    /// Маршрут был включён — включить снова при запуске.
    pub active: bool,
    pub mute_local: bool,
    /// Общая громкость 0…1.
    pub gain: f64,
    pub muted: bool,
    /// Смещение пары, мс, для этой пары колонок («L|R» → мс).
    pub offsets: BTreeMap<String, f64>,
    /// Громкость колонок 0…1 по id колонки.
    pub speaker_volume: BTreeMap<String, f64>,
    /// Куда уводить звук приложения на этом компьютере (короткий id устройства);
    /// None — глушить динамики.
    pub app_sink: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            app: None,
            speakers: Vec::new(),
            active: false,
            mute_local: true,
            gain: 1.0,
            muted: false,
            offsets: BTreeMap::new(),
            speaker_volume: BTreeMap::new(),
            app_sink: None,
        }
    }
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("AudioHub")
}

fn path() -> PathBuf {
    dir().join("settings.json")
}

impl Settings {
    /// Ключ смещения для текущей пары.
    pub fn pair_key(&self) -> Option<String> {
        (self.speakers.len() == 2).then(|| format!("{}|{}", self.speakers[0], self.speakers[1]))
    }

    pub fn from_json(v: &Value) -> Self {
        let d = Settings::default();
        let map = |k: &str| -> BTreeMap<String, f64> {
            v.get(k)
                .and_then(Value::as_object)
                .map(|o| o.iter().filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f))).collect())
                .unwrap_or_default()
        };
        Settings {
            app: v.get("app").and_then(Value::as_str).map(str::to_string),
            speakers: v
                .get("speakers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).take(2).collect())
                .unwrap_or_default(),
            active: v.get("active").and_then(Value::as_bool).unwrap_or(d.active),
            mute_local: v.get("mute_local").and_then(Value::as_bool).unwrap_or(d.mute_local),
            gain: v.get("gain").and_then(Value::as_f64).unwrap_or(d.gain).clamp(0.0, 1.0),
            muted: v.get("muted").and_then(Value::as_bool).unwrap_or(d.muted),
            offsets: map("offsets"),
            speaker_volume: map("speaker_volume"),
            app_sink: v.get("app_sink").and_then(Value::as_str).map(str::to_string),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "app": self.app,
            "speakers": self.speakers,
            "active": self.active,
            "mute_local": self.mute_local,
            "gain": self.gain,
            "muted": self.muted,
            "offsets": self.offsets,
            "speaker_volume": self.speaker_volume,
            "app_sink": self.app_sink,
        })
    }

    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|v| Settings::from_json(&v))
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(dir());
        let tmp = path().with_extension("tmp");
        if let Ok(text) = serde_json::to_string_pretty(&self.to_json()) {
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut s = Settings::default();
        s.app = Some("Trdo".into());
        s.speakers = vec!["airplay:Den".into(), "cast:Kitchen".into()];
        s.active = true;
        s.gain = 0.6;
        s.offsets.insert(s.pair_key().unwrap(), -7077.0);
        s.speaker_volume.insert("cast:Kitchen".into(), 0.3);
        s.app_sink = Some("{0.0.0.00000000}.{416e}".into());
        assert_eq!(Settings::from_json(&s.to_json()), s);
    }

    #[test]
    fn missing_and_bad_fields_fall_back() {
        let s = Settings::from_json(&json!({"gain": 7, "speakers": ["a", 3, "b", "c"], "app": null}));
        assert_eq!(s.gain, 1.0);
        assert_eq!(s.speakers, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(s.app, None);
        assert!(s.mute_local);
    }
}
