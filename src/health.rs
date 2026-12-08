//! Per-component health shown in the tray and the `status` DM command.

use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Error,
}

#[derive(Default)]
pub struct HealthBoard {
    map: Mutex<BTreeMap<&'static str, (Level, String)>>,
}

impl HealthBoard {
    pub fn set(&self, component: &'static str, level: Level, msg: impl Into<String>) {
        let msg = msg.into();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(component, (level, msg));
    }

    pub fn snapshot(&self) -> Vec<(&'static str, Level, String)> {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.iter().map(|(k, (l, m))| (*k, *l, m.clone())).collect()
    }

    pub fn worst(&self) -> Level {
        self.snapshot()
            .into_iter()
            .map(|(_, l, _)| l)
            .max()
            .unwrap_or(Level::Ok)
    }

    /// Problems only, one per line, for the tray menu and `status`.
    pub fn problems(&self) -> Vec<String> {
        self.snapshot()
            .into_iter()
            .filter(|(_, l, _)| matches!(l, Level::Warn | Level::Error))
            .map(|(k, _, m)| format!("{k}: {m}"))
            .collect()
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_level_wins() {
        let h = HealthBoard::default();
        h.set("toast", Level::Ok, "");
        h.set("graph", Level::Error, "consent required");
        h.set("gpu", Level::Warn, "NVML missing");
        assert_eq!(h.worst(), Level::Error);
        assert_eq!(h.problems().len(), 2);
        h.set("graph", Level::Ok, "");
        assert_eq!(h.worst(), Level::Warn);
    }
}
