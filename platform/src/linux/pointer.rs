//! Where the injected pointer is on this screen, for the absolute pointer
//! device the injector drives.
//!
//! The controller tracks the pointer on this screen by adding up the
//! deltas it forwards, and decides edge crossings from that. Replaying
//! those deltas through a *relative* device lets this machine's own
//! pointer acceleration (libinput) move the real cursor further than the
//! controller's model, and a relative device can't place the cursor at
//! the entry point either. The two then disagree about where the edges
//! are. Driving an absolute device from the same arithmetic the
//! controller uses keeps the real cursor exactly where the controller
//! thinks it is.

/// The top of the absolute axes' range. The compositor (or X server) maps
/// `0..=ABS_MAX` onto the whole desktop, so this only sets the precision.
pub(super) const ABS_MAX: i32 = 32_767;

/// The pointer's position in screen pixels, on a screen of a known size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PointerPosition {
    width: i32,
    height: i32,
    x: i32,
    y: i32,
}

impl PointerPosition {
    /// The middle of a `width` x `height` screen.
    pub fn centred(width: u32, height: u32) -> Self {
        let (width, height) = (to_extent(width), to_extent(height));
        Self {
            width,
            height,
            x: width / 2,
            y: height / 2,
        }
    }

    /// The same point on a screen that is now `width` x `height`.
    pub fn resized(self, width: u32, height: u32) -> Self {
        Self {
            width: to_extent(width),
            height: to_extent(height),
            ..self
        }
        .clamped(self.x, self.y)
    }

    /// The pointer moved to `(x, y)`, kept on screen.
    pub fn warped(self, x: i32, y: i32) -> Self {
        self.clamped(x, y)
    }

    /// The pointer moved by `(dx, dy)`, kept on screen the way the
    /// controller keeps its own copy of it.
    pub fn moved(self, dx: i32, dy: i32) -> Self {
        self.clamped(self.x.saturating_add(dx), self.y.saturating_add(dy))
    }

    /// The position on the absolute axes, `0..=ABS_MAX` on each.
    pub fn abs_value(self) -> (i32, i32) {
        (scale(self.x, self.width), scale(self.y, self.height))
    }

    fn clamped(self, x: i32, y: i32) -> Self {
        Self {
            x: x.clamp(0, self.width - 1),
            y: y.clamp(0, self.height - 1),
            ..self
        }
    }
}

fn to_extent(size: u32) -> i32 {
    i32::try_from(size).unwrap_or(i32::MAX).max(1)
}

fn scale(value: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let scaled = i64::from(value) * i64::from(ABS_MAX) / i64::from(extent - 1);
    scaled.clamp(0, i64::from(ABS_MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_in_the_middle() {
        assert_eq!(
            PointerPosition::centred(1920, 1080),
            PointerPosition::centred(1920, 1080).warped(960, 540)
        );
    }

    #[test]
    fn the_screen_corners_map_to_the_ends_of_the_axes() {
        let p = PointerPosition::centred(1920, 1080);
        assert_eq!(p.warped(0, 0).abs_value(), (0, 0));
        assert_eq!(p.warped(1919, 1079).abs_value(), (ABS_MAX, ABS_MAX));
    }

    #[test]
    fn moves_add_up_and_stop_at_the_edges_like_the_controllers_copy() {
        let p = PointerPosition::centred(1000, 600).warped(1, 300);
        assert_eq!(p.moved(-5, 0), p.warped(0, 300));
        assert_eq!(p.moved(5000, 5000), p.warped(999, 599));
        assert_eq!(p.moved(10, -20).moved(5, 5), p.warped(16, 285));
    }

    #[test]
    fn a_warp_outside_the_screen_lands_on_its_edge() {
        let p = PointerPosition::centred(800, 600);
        assert_eq!(p.warped(-10, 900), p.warped(0, 599));
    }

    #[test]
    fn resizing_keeps_the_pointer_on_the_new_screen() {
        let p = PointerPosition::centred(1920, 1080).warped(1900, 1000);
        assert_eq!(
            p.resized(1280, 720),
            PointerPosition::centred(1280, 720).warped(1279, 719)
        );
    }

    #[test]
    fn a_degenerate_screen_never_divides_by_zero() {
        let p = PointerPosition::centred(0, 0);
        assert_eq!(p.moved(5, 5).abs_value(), (0, 0));
    }

    #[test]
    fn huge_deltas_do_not_overflow() {
        let p = PointerPosition::centred(1920, 1080);
        assert_eq!(p.moved(i32::MAX, i32::MIN), p.warped(1919, 0));
    }
}
