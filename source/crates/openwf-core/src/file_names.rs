//! Shared safety checks for file names that may reach the Windows filesystem.

/// Windows reserves these 22 DOS device names regardless of extension, case,
/// or trailing spaces/dots in the first dot-separated component.
const RESERVED_DOS_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// True when the first dot-segment of `value`, ignoring case and trailing
/// spaces/dots, names a reserved Windows DOS device.
///
/// Examples rejected: `CON`, `nul.txt`, `COM1 .log`, `LPT9..cache`.
/// Examples allowed: `console.txt`, `my-CON.bin`, `COM10.bin`.
pub fn is_windows_reserved_device_name(value: &str) -> bool {
    let first_segment = value.split('.').next().unwrap_or_default();
    let trimmed = first_segment.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    RESERVED_DOS_DEVICE_NAMES.contains(&upper.as_str())
}

#[cfg(test)]
mod tests {
    use super::is_windows_reserved_device_name;

    #[test]
    fn rejects_all_22_reserved_device_names_case_insensitively() {
        for name in [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ] {
            assert!(is_windows_reserved_device_name(name), "{name}");
            assert!(
                is_windows_reserved_device_name(&name.to_ascii_lowercase()),
                "lowercase {name}"
            );
            assert!(
                is_windows_reserved_device_name(&format!("{name}.txt")),
                "{name}.txt"
            );
            assert!(
                is_windows_reserved_device_name(&format!("{name} .ext")),
                "{name} .ext"
            );
        }
    }

    #[test]
    fn allows_non_reserved_names_and_reserved_substrings() {
        for name in [
            "console.txt",
            "my-CON.bin",
            "COM10.bin",
            "CONIN$",
            "COM0.bin",
            "LPT10.txt",
            "",
        ] {
            assert!(!is_windows_reserved_device_name(name), "{name:?}");
        }
    }
}
