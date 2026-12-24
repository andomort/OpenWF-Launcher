use serde::{Deserialize, Serialize};

/// First game major version whose Bootstrapper is injected as `dwmapi.dll`.
///
/// This rule comes from the observed OpenWF distribution and the current
/// community CLI. Older builds use `wtsapi32.dll`. It is a recipe hint, not a
/// claim that the bootstrapper works for every build in either range.
pub const BOOTSTRAPPER_DWMAPI_MIN_MAJOR: u64 = 29;

/// Bootstrapper DLL name selected by the build's major version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BootstrapperDll {
    Dwmapi,
    Wtsapi32,
}

impl BootstrapperDll {
    /// File name placed next to the game executable in a managed instance.
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Dwmapi => "dwmapi.dll",
            Self::Wtsapi32 => "wtsapi32.dll",
        }
    }
}

/// Capabilities derived from the selected target's displayed game version.
///
/// Unknown or non-numeric versions produce no guessed capabilities. A later
/// stage can add profile and service rules without scattering version checks
/// through the installer or UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCapabilities {
    pub game_major: Option<u64>,
    pub bootstrapper_dll: Option<BootstrapperDll>,
    /// Modern executables need Sideloadify so Windows loads the injected DLL.
    /// Observed working community rule: game major 38 and newer.
    pub sideload_required: Option<bool>,
}

/// Read the leading numeric major component of a normalized game version.
///
/// For example, `44.1.4.1` and `44.1.4.1 (hotfix)` both have major version 44.
/// A label without leading digits has no known major version.
pub fn game_major_version(version_text: &str) -> Option<u64> {
    let trimmed = version_text.trim_start();
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let next = trimmed[digits.len()..].chars().next();
    if next.is_some_and(|character| character.is_ascii_alphabetic()) {
        return None;
    }
    digits.parse().ok()
}

/// Evaluate the initial capability rules for a target display version.
pub fn capabilities_for_game_version(version_text: &str) -> BuildCapabilities {
    let game_major = game_major_version(version_text);
    let bootstrapper_dll = game_major.map(|major| {
        if major >= BOOTSTRAPPER_DWMAPI_MIN_MAJOR {
            BootstrapperDll::Dwmapi
        } else {
            BootstrapperDll::Wtsapi32
        }
    });
    BuildCapabilities {
        game_major,
        bootstrapper_dll,
        sideload_required: game_major.map(|major| major >= 38),
    }
}

#[cfg(test)]
mod tests {
    use super::{BootstrapperDll, capabilities_for_game_version, game_major_version};

    #[test]
    fn reads_numeric_major_versions_and_rejects_ambiguous_labels() {
        assert_eq!(game_major_version("44.1.4.1"), Some(44));
        assert_eq!(game_major_version(" 13.1.1"), Some(13));
        assert_eq!(game_major_version("44x"), None);
        assert_eq!(game_major_version("hotfix"), None);
        assert_eq!(game_major_version(""), None);
    }

    #[test]
    fn bootstrapper_name_changes_at_the_u29_boundary() {
        assert_eq!(
            capabilities_for_game_version("28.9.9").bootstrapper_dll,
            Some(BootstrapperDll::Wtsapi32)
        );
        assert_eq!(
            capabilities_for_game_version("29.0.0").bootstrapper_dll,
            Some(BootstrapperDll::Dwmapi)
        );
        assert_eq!(
            capabilities_for_game_version("44.1.4.1").bootstrapper_dll,
            Some(BootstrapperDll::Dwmapi)
        );
        assert_eq!(
            capabilities_for_game_version("unknown").bootstrapper_dll,
            None
        );
        assert_eq!(
            capabilities_for_game_version("38.0.0").sideload_required,
            Some(true)
        );
        assert_eq!(
            capabilities_for_game_version("37.0.6").sideload_required,
            Some(false)
        );
        assert_eq!(
            capabilities_for_game_version("unknown").sideload_required,
            None
        );
        assert_eq!("dwmapi.dll", BootstrapperDll::Dwmapi.file_name());
    }
}
