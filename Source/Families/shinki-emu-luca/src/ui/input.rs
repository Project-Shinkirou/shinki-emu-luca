//! Shared hit testing for layered UI items.
//!
//! Coordinates are always base-resolution coordinates after the host frame
//! has been mapped through [`crate::config::ScreenConfig::pointer_to_base`].
//! Rectangles and circles follow half-open rectangle bounds and inclusive
//! circle radius, and each item can carry scroll/layer and sub-object offsets.

/// Geometric shape of one hit-testable element.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HitShape {
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    Circle {
        x: f64,
        y: f64,
        radius: f64,
    },
}

impl HitShape {
    pub fn rect(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self::Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub fn circle(x: f64, y: f64, radius: f64) -> Self {
        Self::Circle { x, y, radius }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        match *self {
            Self::Rect {
                x: left,
                y: top,
                width,
                height,
            } => {
                width > 0.0
                    && height > 0.0
                    && x >= left
                    && x < left + width
                    && y >= top
                    && y < top + height
            }
            Self::Circle {
                x: center_x,
                y: center_y,
                radius,
            } => {
                if radius < 0.0 {
                    return false;
                }
                let dx = x - center_x;
                let dy = y - center_y;
                dx * dx + dy * dy <= radius * radius
            }
        }
    }

    fn translate(mut self, dx: f64, dy: f64) -> Self {
        match &mut self {
            Self::Rect { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
            Self::Circle { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
        self
    }
}

/// One element considered by the layered selector.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitItem {
    pub shape: HitShape,
    /// Scroll or layer offset applied to the item position.
    pub layer_offset: [f64; 2],
    /// Offset of a sub-object inside its parent item.
    pub child_offset: [f64; 2],
    pub visible: bool,
    pub active: bool,
}

impl HitItem {
    pub fn new(shape: HitShape) -> Self {
        Self {
            shape,
            layer_offset: [0.0, 0.0],
            child_offset: [0.0, 0.0],
            visible: true,
            active: true,
        }
    }

    pub fn with_layer_offset(mut self, x: f64, y: f64) -> Self {
        self.layer_offset = [x, y];
        self
    }

    pub fn with_child_offset(mut self, x: f64, y: f64) -> Self {
        self.child_offset = [x, y];
        self
    }

    pub fn with_flags(mut self, visible: bool, active: bool) -> Self {
        self.visible = visible;
        self.active = active;
        self
    }

    /// Apply the original `cItemSelect` item flag word: the low byte must be
    /// zero for an item to exist at all, and the high byte must then be
    /// non-zero for it to receive input.
    pub fn with_selector_flags(mut self, flags: u16) -> Self {
        let low = (flags & 0xff) as u8;
        let high = (flags >> 8) as u8;
        self.visible = low == 0;
        self.active = low == 0 && high != 0;
        self
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !self.visible || !self.active {
            return false;
        }
        let shape = self
            .shape
            .translate(self.layer_offset[0], self.layer_offset[1])
            .translate(self.child_offset[0], self.child_offset[1]);
        shape.contains(x, y)
    }
}

/// Return the topmost visible/active item under `(x, y)`.
pub fn hit_topmost(items: &[HitItem], x: f64, y: f64) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, item)| item.contains(x, y).then_some(index))
}

/// Same-id dispatch throttle from the original `cItemSelect` dispatch
/// (`0x1401E3450`).
///
/// The original gates dispatch to the same item id by 60.0 ms:
/// `id != last_id || (repeat_gate == 0 && dt >= 60.0)`, using the stored
/// timestamp (`+0x1938`) or the override time (`+0x1948`/`+0x1960`) as the
/// effective clock and the repeat/gate counter (`+0x1940`) to suppress
/// repeats altogether.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SelectorDispatchGate {
    /// Last dispatched item id (`+0x1930`).
    pub last_id: Option<u32>,
    /// Timestamp of the last dispatch in milliseconds (`+0x1938`).
    pub last_time_ms: f64,
    /// Non-zero blocks re-dispatch of the same id (`+0x1940`).
    pub repeat_gate: u32,
    /// Optional clock value used instead of `now_ms` (`+0x1948`).
    pub override_time_ms: Option<f64>,
    /// Selects `override_time_ms` as the effective clock (`+0x1960`).
    pub use_override: bool,
}

impl SelectorDispatchGate {
    const SAME_ID_THROTTLE_MS: f64 = 60.0;

    fn effective_time(&self, now_ms: f64) -> f64 {
        if self.use_override {
            self.override_time_ms.unwrap_or(now_ms)
        } else {
            now_ms
        }
    }

    /// Return whether `id` may dispatch at `now_ms`.
    ///
    /// Non-finite effective times never allow a dispatch.
    pub fn allow(&self, id: u32, now_ms: f64) -> bool {
        let effective = self.effective_time(now_ms);
        if !effective.is_finite() {
            return false;
        }
        if self.last_id != Some(id) {
            return true;
        }
        if self.repeat_gate != 0 {
            return false;
        }
        effective - self.last_time_ms >= Self::SAME_ID_THROTTLE_MS
    }

    /// Record a successful dispatch of `id` at `now_ms`.
    ///
    /// Callers must only call this after [`Self::allow`] returned `true`;
    /// non-finite effective times leave the stored state unchanged.
    pub fn record(&mut self, id: u32, now_ms: f64) {
        let effective = self.effective_time(now_ms);
        if effective.is_finite() {
            self.last_id = Some(id);
            self.last_time_ms = effective;
        }
    }

    /// Gate and record in one step, returning whether `id` dispatched.
    pub fn try_dispatch(&mut self, id: u32, now_ms: f64) -> bool {
        if self.allow(id, now_ms) {
            self.record(id, now_ms);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_rect_uses_half_open_bounds_and_offsets() {
        let item = HitItem::new(HitShape::rect(10.0, 20.0, 100.0, 40.0))
            .with_layer_offset(5.0, -2.0)
            .with_child_offset(-1.0, 3.0);
        assert!(item.contains(14.0, 21.0));
        assert!(item.contains(113.0, 60.9));
        assert!(!item.contains(13.9, 21.0));
        assert!(!item.contains(114.0, 21.0));
        assert!(!item.contains(14.0, 61.0));
        assert!(!HitShape::rect(0.0, 0.0, 0.0, 10.0).contains(0.0, 5.0));
    }

    #[test]
    fn hit_circle_and_flags_match_selector_rules() {
        let circle = HitItem::new(HitShape::circle(50.0, 50.0, 10.0));
        assert!(circle.contains(60.0, 50.0));
        assert!(circle.contains(50.0, 40.0));
        assert!(!circle.contains(57.1, 57.1));
        assert!(!HitShape::circle(0.0, 0.0, -1.0).contains(0.0, 0.0));
        assert!(!HitItem::new(HitShape::rect(0.0, 0.0, 10.0, 10.0))
            .with_flags(false, true)
            .contains(1.0, 1.0));
        assert!(!HitItem::new(HitShape::rect(0.0, 0.0, 10.0, 10.0))
            .with_flags(true, false)
            .contains(1.0, 1.0));
        let visible_only = HitItem::new(HitShape::rect(0.0, 0.0, 10.0, 10.0))
            .with_selector_flags(0x0000);
        assert!(visible_only.visible);
        assert!(!visible_only.active);
        assert!(!visible_only.contains(1.0, 1.0));
        let enabled = HitItem::new(HitShape::rect(0.0, 0.0, 10.0, 10.0))
            .with_selector_flags(0x0100);
        assert!(enabled.visible && enabled.active);
        assert!(enabled.contains(1.0, 1.0));
        let excluded = HitItem::new(HitShape::rect(0.0, 0.0, 10.0, 10.0))
            .with_selector_flags(0x0101);
        assert!(!excluded.visible && !excluded.active);
        assert!(!excluded.contains(1.0, 1.0));
    }

    #[test]
    fn hit_topmost_prefers_last_matching_layer() {
        let items = [
            HitItem::new(HitShape::rect(0.0, 0.0, 100.0, 100.0)),
            HitItem::new(HitShape::rect(10.0, 10.0, 50.0, 50.0)),
            HitItem::new(HitShape::rect(20.0, 20.0, 50.0, 50.0)).with_flags(false, true),
        ];
        assert_eq!(hit_topmost(&items, 25.0, 25.0), Some(1));
        assert_eq!(hit_topmost(&items, 5.0, 5.0), Some(0));
        assert_eq!(hit_topmost(&items, 200.0, 200.0), None);
    }

    #[test]
    fn selector_gate_allows_first_and_different_ids() {
        let mut gate = SelectorDispatchGate::default();
        assert_eq!(gate.last_id, None);
        assert_eq!(gate.last_time_ms, 0.0);
        assert_eq!(gate.repeat_gate, 0);
        assert_eq!(gate.override_time_ms, None);
        assert!(!gate.use_override);

        assert!(gate.allow(7, 100.0));
        assert!(gate.try_dispatch(7, 100.0));
        assert_eq!(gate.last_id, Some(7));
        assert_eq!(gate.last_time_ms, 100.0);

        assert!(gate.allow(8, 100.0));
        assert!(gate.try_dispatch(8, 101.0));
        assert_eq!(gate.last_id, Some(8));
        assert_eq!(gate.last_time_ms, 101.0);
    }

    #[test]
    fn selector_gate_throttles_same_id_for_60ms() {
        let mut gate = SelectorDispatchGate::default();
        assert!(gate.try_dispatch(3, 100.0));
        assert!(!gate.allow(3, 100.0));
        assert!(!gate.allow(3, 159.999));
        assert!(!gate.try_dispatch(3, 159.999));
        assert_eq!(gate.last_time_ms, 100.0);

        assert!(gate.allow(3, 160.0));
        assert!(gate.try_dispatch(3, 160.0));
        assert_eq!(gate.last_time_ms, 160.0);
    }

    #[test]
    fn selector_gate_repeat_gate_blocks_same_id() {
        let mut gate = SelectorDispatchGate::default();
        assert!(gate.try_dispatch(4, 10.0));
        gate.repeat_gate = 1;
        assert!(!gate.allow(4, 10.0));
        assert!(!gate.allow(4, 10_000.0));
        assert!(!gate.try_dispatch(4, 10_000.0));
        assert_eq!(gate.last_time_ms, 10.0);
        assert!(gate.allow(5, 10.0));
    }

    #[test]
    fn selector_gate_uses_override_time_when_enabled() {
        let mut gate = SelectorDispatchGate {
            use_override: true,
            override_time_ms: Some(500.0),
            ..SelectorDispatchGate::default()
        };
        assert!(gate.try_dispatch(1, 0.0));
        assert_eq!(gate.last_time_ms, 500.0);
        assert!(!gate.allow(1, 1_000.0));

        gate.override_time_ms = Some(559.999);
        assert!(!gate.allow(1, 1_000.0));
        gate.override_time_ms = Some(560.0);
        assert!(gate.allow(1, 1_000.0));
        assert!(gate.try_dispatch(1, 1_000.0));
        assert_eq!(gate.last_time_ms, 560.0);

        gate.use_override = false;
        assert!(!gate.allow(1, 561.0));
        assert!(gate.allow(1, 620.0));
    }

    #[test]
    fn selector_gate_is_safe_for_non_finite_time() {
        let mut gate = SelectorDispatchGate::default();
        assert!(!gate.allow(9, f64::NAN));
        assert!(!gate.try_dispatch(9, f64::NAN));
        assert_eq!(gate.last_id, None);
        assert_eq!(gate.last_time_ms, 0.0);

        assert!(gate.try_dispatch(9, 100.0));
        assert!(!gate.allow(9, f64::NAN));
        assert!(!gate.allow(10, f64::NAN));
        gate.record(10, f64::NAN);
        assert_eq!(gate.last_id, Some(9));
        assert_eq!(gate.last_time_ms, 100.0);

        gate.use_override = true;
        gate.override_time_ms = Some(f64::NAN);
        assert!(!gate.allow(11, 1_000.0));
    }
}



