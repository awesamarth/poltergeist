//! jevdrive fork: cuts of upstream work that costs time and buys nothing for jevdrive.
//!
//! Every cut is on by default. `JEVD_KEEP=name,name` (or `all`) in the daemon's environment restores the
//! upstream behaviour, for A/B measurements.

use std::sync::OnceLock;

/// Is the named cut active (upstream behaviour skipped)?
pub fn cut(name: &str) -> bool {
    static KEEP: OnceLock<Vec<String>> = OnceLock::new();
    let keep = KEEP.get_or_init(|| {
        std::env::var("JEVD_KEEP")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    });
    !keep.iter().any(|k| k == name || k == "all")
}
