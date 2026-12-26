//! Atlas-backed title pages and their input rectangles.
use super::{DestRect, MenuItem, SourceRect, TitleMenuAction, TitleScreen, row_column_groups};
use crate::{
    cz::Image,
    profile_model::title_pages::{Pages, Rule},
    scene::Canvas,
    ui::{ArrowSheet, draw_image},
};

struct Row {
    items: Vec<MenuItem>,
    routes: Vec<TitleMenuAction>,
}

pub(crate) struct Flip {
    extra: bool,
    other: Option<Row>,
    arrows: [u16; 3],
}

fn glyphs(image: &Image, model: &Pages, row: usize, scale: f32, band: i32) -> Option<Row> {
    let pitch = usize::from(model.pitch);
    let top = row.checked_mul(pitch)?;
    if top.checked_add(pitch)? > image.height as usize || !scale.is_finite() || scale <= 0. {
        return None;
    }
    let groups = row_column_groups(image, top, top + pitch - 1);
    let routes = model.rows.get(row)?;
    if groups.is_empty() || routes.len() != groups.len() {
        return None;
    }
    let routes = routes
        .iter()
        .map(|name| {
            if let Some(&value) = model.entry.get(name) {
                TitleMenuAction::Scenario {
                    variable: model.variable,
                    value,
                }
            } else if name.eq_ignore_ascii_case("start") {
                TitleMenuAction::Start
            } else {
                TitleMenuAction::Task(name.clone())
            }
        })
        .collect();
    let height = (pitch as f32 * scale).round().max(1.) as u32;
    let items = groups
        .iter()
        .enumerate()
        .map(|(i, &(lo, hi))| {
            let x = (lo as f32 * scale).round() as i32;
            let width = ((hi - lo + 1) as f32 * scale).round().max(1.) as u32;
            let pad = |n: usize| (n.min(pitch / 2) as f32 * scale).round() as i32;
            let left = pad(if i > 0 {
                lo.saturating_sub(groups[i - 1].1 + 1) / 2
            } else {
                lo
            });
            let right = pad(groups
                .get(i + 1)
                .map_or(image.width as usize, |v| v.0)
                .saturating_sub(hi + 1)
                / 2);
            let source = SourceRect {
                x: lo as u32,
                y: top as u32,
                width: (hi - lo + 1) as u32,
                height: pitch as u32,
            };
            let dest = DestRect {
                x,
                y: band,
                width,
                height,
            };
            MenuItem {
                x: x - left,
                y: band,
                width: width as i32 + left + right,
                height: height as i32,
                normal: source,
                normal_dest: dest,
                selected: None,
                selected_dest: None,
            }
        })
        .collect();
    Some(Row { items, routes })
}

pub(crate) fn bind(
    title: &mut TitleScreen,
    model: &Pages,
    rule: &Rule,
    restore_extra: bool,
) -> Option<()> {
    let strip = title.menu.as_mut()?;
    let build = |row| glyphs(&strip.image, model, row, strip.scale, title.band_y);
    let primary = build(rule.row)?;
    let other = if rule.single {
        None
    } else {
        Some(build(model.extra)?)
    };
    title.items = primary.items;
    title.menu_routes = primary.routes;
    strip.items.clone_from(&title.items);
    title.alternate = Some(Flip {
        extra: false,
        other,
        arrows: model.arrows,
    });
    if restore_extra {
        turn(title);
    }
    Some(())
}

pub(crate) fn turn(title: &mut TitleScreen) -> bool {
    let (Some(flip), Some(strip)) = (&mut title.alternate, &mut title.menu) else {
        return false;
    };
    let Some(other) = &mut flip.other else {
        return false;
    };
    std::mem::swap(&mut other.items, &mut title.items);
    std::mem::swap(&mut other.routes, &mut title.menu_routes);
    strip.items.clone_from(&title.items);
    flip.extra = !flip.extra;
    true
}

impl Flip {
    pub(crate) fn extra(&self) -> bool {
        self.extra
    }
    fn rect(&self, arrow: &ArrowSheet) -> Option<DestRect> {
        self.other.as_ref()?;
        let [left, right, top] = self.arrows;
        let px = |v: u32| (v as f32 * arrow.scale).round() as i32;
        Some(DestRect {
            x: px(u32::from(if self.extra { left } else { right })),
            y: px(u32::from(top)),
            width: px(arrow.image.width / 2).max(1) as u32,
            height: px(arrow.image.height / 2).max(1) as u32,
        })
    }
    pub(crate) fn hit(&self, arrow: &ArrowSheet, x: f64, y: f64) -> bool {
        self.rect(arrow).is_some_and(|r| {
            (f64::from(r.x)..f64::from(r.x) + f64::from(r.width)).contains(&x)
                && (f64::from(r.y)..f64::from(r.y) + f64::from(r.height)).contains(&y)
        })
    }
    pub(super) fn draw(&self, canvas: &mut Canvas, arrow: &ArrowSheet) {
        if let Some(r) = self.rect(arrow) {
            let w = arrow.image.width / 2;
            draw_image(
                canvas,
                &arrow.image,
                if self.extra { 0 } else { w },
                0,
                w,
                arrow.image.height / 2,
                r.x,
                r.y,
                r.width,
                r.height,
                1.,
            );
        }
    }
}
