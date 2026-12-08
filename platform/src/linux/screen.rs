//! This machine's screen size, as far as a daemon with no display-server
//! connection can tell.
//!
//! The size matters twice over: the controller lays this screen out and
//! tracks the pointer on it in these pixels, and the injector maps those
//! pixels onto its absolute pointer axes. Both read it from here, so they
//! always agree.

use std::fs;
use std::path::Path;

/// Used when nothing better is known.
pub const FALLBACK_SCREEN_SIZE: (u32, u32) = (1920, 1080);

const DRM_CLASS: &str = "/sys/class/drm";

/// `FLOW_SCREEN_SIZE=WIDTHxHEIGHT` when set; otherwise the current mode of
/// the one connected display, when there is exactly one. With several
/// displays the desktop's arrangement is unknown here, so it's left to the
/// caller's fallback.
pub fn screen_size() -> Option<(u32, u32)> {
    std::env::var("FLOW_SCREEN_SIZE")
        .ok()
        .and_then(|raw| parse_size(&raw))
        .or_else(drm_screen_size)
}

/// [`screen_size`], or [`FALLBACK_SCREEN_SIZE`].
pub fn screen_size_or_fallback() -> (u32, u32) {
    screen_size().unwrap_or(FALLBACK_SCREEN_SIZE)
}

fn drm_screen_size() -> Option<(u32, u32)> {
    let connected: Vec<(u32, u32)> = fs::read_dir(DRM_CLASS)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| connector_mode(&entry.path()))
        .collect();
    match connected.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// The preferred (first listed) mode of a connected connector.
fn connector_mode(connector: &Path) -> Option<(u32, u32)> {
    let status = fs::read_to_string(connector.join("status")).ok()?;
    if status.trim() != "connected" {
        return None;
    }
    let modes = fs::read_to_string(connector.join("modes")).ok()?;
    modes.lines().next().and_then(parse_size)
}

/// `"1920x1080"`, also with a trailing mode flag such as `"1920x1080i"`.
fn parse_size(raw: &str) -> Option<(u32, u32)> {
    let (width, height) = raw.trim().split_once('x')?;
    let digits = |s: &str| -> Option<u32> {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        s[..end].parse().ok().filter(|n| *n > 0)
    };
    Some((digits(width.trim())?, digits(height.trim())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_flagged_modes() {
        assert_eq!(parse_size("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_size(" 2560x1440\n"), Some((2560, 1440)));
        assert_eq!(parse_size("1920x1080i"), Some((1920, 1080)));
    }

    #[test]
    fn rejects_what_is_not_a_size() {
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("wide"), None);
        assert_eq!(parse_size("0x1080"), None);
        assert_eq!(parse_size("1920x"), None);
    }

    #[test]
    fn reads_only_connected_connectors() {
        let root = std::env::temp_dir().join(format!("flow-drm-{}", std::process::id()));
        let on = root.join("card0-HDMI-A-1");
        let off = root.join("card0-DP-1");
        fs::create_dir_all(&on).unwrap();
        fs::create_dir_all(&off).unwrap();
        fs::write(on.join("status"), "connected\n").unwrap();
        fs::write(on.join("modes"), "2560x1440\n1920x1080\n").unwrap();
        fs::write(off.join("status"), "disconnected\n").unwrap();
        fs::write(off.join("modes"), "").unwrap();

        assert_eq!(connector_mode(&on), Some((2560, 1440)));
        assert_eq!(connector_mode(&off), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
