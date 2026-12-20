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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layered_hits_cover_rect_circle_offsets_and_flags() {
        let items = vec![
            HitItem::new(HitShape::rect(10.0, 10.0, 20.0, 10.0)),
            HitItem::new(HitShape::circle(60.0, 30.0, 5.0)).with_layer_offset(-10.0, 4.0),
            HitItem::new(HitShape::rect(0.0, 0.0, 100.0, 100.0))
                .with_child_offset(4.0, 6.0)
                .with_flags(false, true),
        ];
        assert_eq!(hit_topmost(&items, 10.0, 10.0), Some(0));
        assert_eq!(hit_topmost(&items, 30.0, 20.0), None, "right/bottom edges are open");
        assert_eq!(hit_topmost(&items, 50.0, 34.0), Some(1), "offset circle hit");
        assert_eq!(hit_topmost(&items, 56.0, 34.0), None, "outside circle radius misses");
        assert_eq!(hit_topmost(&items, 4.0, 6.0), None, "hidden item is skipped");
        let active_disabled = HitItem::new(HitShape::rect(0.0, 0.0, 8.0, 8.0))
            .with_flags(true, false);
        assert!(!active_disabled.contains(1.0, 1.0));
    }
}
