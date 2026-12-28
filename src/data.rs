//! Built-in reference data: idf.py command docs and peripheral cheat sheets,
//! embedded from `data/*.json` at compile time and shipped inside the WASM.

use serde::Deserialize;

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct ArgDoc {
    pub flag: String,
    pub required: bool,
    pub desc: String,
    #[serde(default)]
    pub placeholder: String,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct IdfCommandDoc {
    pub id: String,
    pub category: String,
    pub syntax: String,
    pub summary: String,
    #[serde(default)]
    pub args: Vec<ArgDoc>,
    pub example: String,
    #[serde(default)]
    pub warns: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct FnDoc {
    pub sig: String,
    pub desc: String,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct PeripheralCard {
    pub id: String,
    pub title: String,
    pub headers: Vec<String>,
    /// Primary driver component (ESP-IDF v5.x splits `driver` into
    /// `esp_driver_*` — the include path stays `driver/xxx.h`).
    pub component: String,
    /// Further components the skeleton needs besides `component`
    /// (e.g. `sdmmc` + `fatfs` for the SD card cards).
    #[serde(default)]
    pub extra_components: Vec<String>,
    #[serde(default)]
    pub since: Option<String>,
    pub functions: Vec<FnDoc>,
    pub skeleton: String,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl PeripheralCard {
    /// All components one-click "add to main/CMakeLists.txt" should ensure.
    #[allow(dead_code)] // the web view derives the same list from `component` + `extra_components`
    pub fn components(&self) -> Vec<String> {
        let mut out = vec![self.component.clone()];
        for c in &self.extra_components {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    }
}

#[derive(Deserialize)]
struct CommandsFile {
    commands: Vec<IdfCommandDoc>,
}

#[derive(Deserialize)]
struct PeripheralsFile {
    cards: Vec<PeripheralCard>,
}

static COMMANDS: std::sync::OnceLock<Vec<IdfCommandDoc>> = std::sync::OnceLock::new();
static PERIPHERALS: std::sync::OnceLock<Vec<PeripheralCard>> = std::sync::OnceLock::new();

pub fn commands() -> &'static [IdfCommandDoc] {
    COMMANDS
        .get_or_init(|| {
            let f: CommandsFile = serde_json::from_str(include_str!("../data/commands.json"))
                .expect("data/commands.json must be valid");
            f.commands
        })
        .as_slice()
}

pub fn peripherals() -> &'static [PeripheralCard] {
    PERIPHERALS
        .get_or_init(|| {
            let f: PeripheralsFile = serde_json::from_str(include_str!("../data/peripherals.json"))
                .expect("data/peripherals.json must be valid");
            f.cards
        })
        .as_slice()
}

#[allow(dead_code)]
pub fn command(id: &str) -> Option<&'static IdfCommandDoc> {
    commands().iter().find(|c| c.id == id)
}

/// Interactive commands that must run in a PTY terminal instead of a stream.
pub fn is_terminal_command(id: &str) -> bool {
    matches!(id, "monitor" | "menuconfig")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_data_parses() {
        assert_eq!(commands().len(), 14);
        assert!(command("set-target").is_some());
        assert!(command("set-target").unwrap().warns.iter().any(|w| w.contains("sdkconfig")));
        assert_eq!(peripherals().len(), 18);
        let i2c = peripherals().iter().find(|c| c.id == "i2c").unwrap();
        assert_eq!(i2c.headers, ["driver/i2c_master.h"]);
        assert_eq!(i2c.component, "esp_driver_i2c");
        assert_eq!(i2c.components(), ["esp_driver_i2c"]);
        assert!(i2c.skeleton.contains("i2c_new_master_bus"));
        assert!(i2c.notes.iter().any(|n| n.contains("deprecated")));
        // multi-component cards list their extras
        let sdspi = peripherals().iter().find(|c| c.id == "sdspi").unwrap();
        assert_eq!(sdspi.components(), ["esp_driver_sdspi", "esp_driver_spi", "sdmmc", "fatfs"]);
        // every card carries a component and a non-empty skeleton
        for card in peripherals() {
            assert!(!card.component.is_empty(), "{} has no component", card.id);
            assert!(!card.skeleton.is_empty(), "{} has no skeleton", card.id);
            assert!(!card.functions.is_empty(), "{} has no functions", card.id);
        }
    }

    #[test]
    fn terminal_commands() {
        assert!(is_terminal_command("monitor"));
        assert!(is_terminal_command("menuconfig"));
        assert!(!is_terminal_command("build"));
    }
}
