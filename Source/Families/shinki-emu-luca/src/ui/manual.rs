//! A manual page and its link sprites share one authored canvas. Link IDs
//! are local to the page. Destination numbers refer to the same book.
use super::draw_image;
use crate::{config::GlobalConfig, cz::Image, profile::ResourceIndex, scene::Canvas};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub(crate) struct Book {
    pages: Vec<Page>,
    background: Option<String>,
    arrow: Option<String>,
}

#[derive(Clone, Debug)]
struct Page {
    name: String,
    links: Vec<(String, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Page(u16),
    Link(u16, u16, u16),
    Background,
    Arrow,
}

fn classify(name: &str) -> Option<(&str, Item)> {
    let stem = name.rsplit('/').next()?;
    let (prefix, tail) = stem.split_once("manual")?;
    if !prefix.is_empty() && !prefix.ends_with('_') {
        return None;
    }
    let kind = match tail {
        "_bg" => Item::Background,
        "_arrow" => Item::Arrow,
        _ => {
            let mut fields = tail.split('_');
            let page = fields.next()?.parse::<u16>().ok()?;
            if page == 0 {
                return None;
            }
            match fields.next() {
                None => Item::Page(page),
                Some("linkto") => {
                    let id = fields.next()?.parse::<u16>().ok()?;
                    let to = fields.next()?.parse::<u16>().ok()?;
                    if fields.next().is_some() || to == 0 {
                        return None;
                    }
                    Item::Link(page, id, to)
                }
                _ => return None,
            }
        }
    };
    Some((prefix, kind))
}

impl Book {
    pub(crate) fn discover(
        names: &[String],
        config: &GlobalConfig,
        exists: impl Fn(&str) -> bool,
    ) -> Self {
        let mut pages = BTreeMap::<String, BTreeMap<u16, String>>::new();
        let mut links = BTreeMap::new();
        let mut backdrops = BTreeMap::new();
        let mut arrow = None;
        for name in names {
            let lower = name.to_ascii_lowercase();
            let Some((prefix, item)) = classify(&lower) else {
                continue;
            };
            if !exists(name) {
                continue;
            }
            match item {
                Item::Page(n) => {
                    pages
                        .entry(prefix.to_owned())
                        .or_default()
                        .insert(n, name.clone());
                }
                Item::Link(n, id, to) => {
                    links.insert((prefix.to_owned(), n, id), (name.clone(), to));
                }
                Item::Background => {
                    backdrops.insert(prefix.to_owned(), name.clone());
                }
                Item::Arrow => {
                    arrow = Some(name.clone());
                }
            }
        }
        let language = config.language_tag();
        // Prefer a complete localized set. Never mix page numbers across
        // editions as they can have different contents and page counts.
        let choices = [
            format!("{language}_"),
            String::new(),
            format!("deck_{language}_"),
            "deck_".into(),
        ];
        let Some((prefix, pages)) = choices
            .iter()
            .find_map(|l| pages.get_key_value(l))
            .or_else(|| pages.first_key_value())
        else {
            return Self::default();
        };
        let nums: BTreeMap<_, _> = pages
            .keys()
            .copied()
            .take(256)
            .enumerate()
            .map(|(idx, n)| (n, idx))
            .collect();
        let background = backdrops
            .get(if prefix.starts_with("deck_") {
                "deck_"
            } else {
                ""
            })
            .cloned();
        let pages = pages
            .iter()
            .take(nums.len())
            .map(|(&n, name)| {
                let from = (prefix.clone(), n, 0u16);
                let to = (prefix.clone(), n, u16::MAX);
                let links = links
                    .range(from..=to)
                    .filter_map(|(_, (image, dest))| Some((image.clone(), *nums.get(dest)?)))
                    .collect();
                Page {
                    name: name.clone(),
                    links,
                }
            })
            .collect();
        Self {
            pages,
            background,
            arrow,
        }
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.pages.iter().map(|p| p.name.clone()).collect()
    }

    pub(crate) fn hit(
        &self,
        index: &ResourceIndex,
        page: usize,
        size: [u32; 2],
        px: f64,
        py: f64,
    ) -> Option<usize> {
        let content = self.pages.get(page)?;
        for (link, dest) in content.links.iter().rev() {
            let Ok(image) = index.image(link) else {
                continue;
            };
            let [x, y, w, h] = rect(&image, size);
            if px >= f64::from(x)
                && py >= f64::from(y)
                && px < f64::from(x + w)
                && py < f64::from(y + h)
            {
                return Some(*dest);
            }
        }
        None
    }

    pub(crate) fn draw(
        &self,
        index: &ResourceIndex,
        canvas: &mut Canvas,
        page: usize,
        hover: Option<usize>,
    ) {
        let Some(entry) = self.pages.get(page) else {
            return;
        };
        let size = [canvas.width, canvas.height];
        let mut paint = |name: &str| {
            if let Ok(image) = index.image(name) {
                let [x, y, w, h] = rect(&image, size);
                draw_image(
                    canvas,
                    &image,
                    0,
                    0,
                    image.width,
                    image.height,
                    x,
                    y,
                    w as u32,
                    h as u32,
                    1.,
                );
            }
        };
        if let Some(name) = self.background.as_deref() {
            paint(name);
        }
        paint(&entry.name);
        for (name, to) in &entry.links {
            if Some(*to) == hover {
                paint(name);
            }
        }
        if let Some(name) = &self.arrow
            && let Ok(image) = index.image(name)
            && image.width == 4 * image.height
            && self.pages.len() > 1
        {
            let side = (canvas.width / 32).min(canvas.height / 10).max(1);
            let x = (canvas.width / 2).saturating_sub(side);
            let y = canvas.height.saturating_sub(side);
            draw_image(
                canvas,
                &image,
                0,
                0,
                image.height * 2,
                image.height,
                x as i32,
                y as i32,
                2 * side,
                side,
                1.,
            );
        }
    }
}

fn rect(image: &Image, size: [u32; 2]) -> [i32; 4] {
    let [w, h] = image.canvas.unwrap_or([image.width, image.height]);
    let sx = size[0] as f32 / w.max(1) as f32;
    let sy = size[1] as f32 / h.max(1) as f32;
    [
        (image.anchor[0] as f32 * sx).round() as i32,
        (image.anchor[1] as f32 * sy).round() as i32,
        (image.width as f32 * sx).round().max(1.) as i32,
        (image.height as f32 * sy).round().max(1.) as i32,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn languages_links_and_device_books_are_distinct() {
        let names = [
            "manual01",
            "manual_BG",
            "manual01_Linkto_1_99",
            "en_manual10",
            "en_manual2",
            "en_manual2_Linkto_2_10",
            "en_manual2_Linkto_3_3",
            "deck_en_manual01",
            "MANUAL_ARROW",
        ]
        .map(String::from);
        let mut config = GlobalConfig::with_frame(1280, 720);
        config.language = "en".into();
        let book = Book::discover(&names, &config, |_| true);
        assert_eq!(book.names(), ["en_manual2", "en_manual10"]);
        assert_eq!(
            book.pages[0].links,
            vec![("en_manual2_Linkto_2_10".to_owned(), 1)]
        );
        assert_eq!(book.background.as_deref(), Some("manual_BG"));
        let mut ja = GlobalConfig::with_frame(1280, 720);
        ja.language = "ja".into();
        assert_eq!(Book::discover(&names, &ja, |_| true).names(), ["manual01"]);
    }
}
