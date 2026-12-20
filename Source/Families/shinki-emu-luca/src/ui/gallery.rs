//! CG gallery / Extra screen presentation, catalog and interaction state.
//!
//! The gallery catalog is built from the engine's CG table (`_cggallery` or
//! `_cgmode` in `PARAM*.PAK`): pages hold ordered gallery entries, where a
//! positive word names one image id and a high word references a group of
//! variant image ids. Package slot domains map image ids to collection keys,
//! which are the lock keys used by the shared system progress store.
//!
//! Preview names come from the engine's own name templates, and chrome roles
//! are discovered from entry-name conventions with geometry derived from the
//! discovered images and the configured base resolution. Unlocked entries show
//! their preview; locked entries show the discovered closed placeholder.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::param::{self, CgTable, ParamPayload};
use crate::profile::ResourceIndex;
use crate::save::native::fnv1a64;
use crate::save::system::SystemDataStore;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::draw_image;

const LOCKED_WORD: u16 = 0xFFFF;
/// Prefix that separates a collection key from a raw image id used when a
/// gallery id has no mapped collection slot.
pub const UNMAPPED_KEY_BASE: u32 = 0x1_0000;
/// Discrete zoom levels (percent) used by the viewer.
pub const ZOOM_LEVELS: [u32; 4] = [100, 150, 200, 300];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GallerySource {
    None,
    Gallery,
    Mode,
}

impl GallerySource {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gallery => "gallery",
            Self::Mode => "mode",
        }
    }
}

/// One package slot domain copied from the CG table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalleryDomain {
    pub id_start: u16,
    pub slots: Vec<u16>,
}

/// One displayable gallery entry: either a single image id or the members of
/// a referenced group, in stored order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalleryItem {
    pub entry_word: u16,
    /// Magnitude of a high-word group reference (1-based), when present.
    pub group_ref: Option<u16>,
    pub members: Vec<u16>,
    /// Unlock keys aligned with `members`.
    pub keys: Vec<u32>,
}

impl GalleryItem {
    pub fn first_image(&self) -> Option<u16> {
        self.members.first().copied()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GalleryPage {
    pub items: Vec<GalleryItem>,
}

/// Data-only gallery catalog derived from one engine CG table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GalleryCatalog {
    pub pages: Vec<GalleryPage>,
    pub groups: Vec<Vec<u16>>,
    pub domains: Vec<GalleryDomain>,
    pub issues: usize,
    pub item_count: usize,
    pub group_ref_count: usize,
    pub standalone_count: usize,
    pub member_count: usize,
    pub unique_ids: usize,
    pub indexed_ids: usize,
    pub collection_count: usize,
    page_offsets: Vec<usize>,
}

fn unlock_key_from_domains(domains: &[GalleryDomain], id: u16) -> Option<u32> {
    for domain in domains {
        let Some(offset) = id.checked_sub(domain.id_start) else {
            continue;
        };
        let Some(slot) = domain.slots.get(usize::from(offset)) else {
            continue;
        };
        if *slot != LOCKED_WORD {
            return Some(u32::from(*slot));
        }
    }
    None
}

fn unlock_key(domains: &[GalleryDomain], id: u16) -> u32 {
    unlock_key_from_domains(domains, id).unwrap_or(UNMAPPED_KEY_BASE | u32::from(id))
}

impl GalleryCatalog {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_cg_table(table: &CgTable) -> Self {
        let mut issues = 0usize;
        let domains: Vec<GalleryDomain> = table
            .domains
            .iter()
            .map(|domain| GalleryDomain {
                id_start: domain.id_start,
                slots: domain.slots.clone(),
            })
            .collect();
        let groups: Vec<Vec<u16>> = table.groups.iter().map(|group| group.ids.clone()).collect();
        let mut pages = Vec::with_capacity(table.pages.len());
        let mut page_offsets = Vec::with_capacity(table.pages.len() + 1);
        let mut item_count = 0usize;
        let mut group_ref_count = 0usize;
        let mut standalone_count = 0usize;
        let mut member_count = 0usize;
        let mut unique: BTreeSet<u16> = BTreeSet::new();
        for page in &table.pages {
            page_offsets.push(item_count);
            let mut items = Vec::with_capacity(page.entries.len());
            for word in &page.entries {
                let (group_ref, members) = if *word >= 0x8000 {
                    let magnitude = 0x1_0000u32 - u32::from(*word);
                    let group_ref = u16::try_from(magnitude).ok();
                    let index = usize::try_from(magnitude.saturating_sub(1)).ok();
                    let members = index
                        .and_then(|index| groups.get(index))
                        .cloned()
                        .unwrap_or_else(|| {
                            issues = issues.saturating_add(1);
                            Vec::new()
                        });
                    group_ref_count = group_ref_count.saturating_add(1);
                    (group_ref, members)
                } else {
                    standalone_count = standalone_count.saturating_add(1);
                    (None, vec![*word])
                };
                member_count = member_count.saturating_add(members.len());
                for id in &members {
                    unique.insert(*id);
                }
                let keys: Vec<u32> = members
                    .iter()
                    .map(|id| unlock_key(&domains, *id))
                    .collect();
                items.push(GalleryItem {
                    entry_word: *word,
                    group_ref,
                    members,
                    keys,
                });
                item_count = item_count.saturating_add(1);
            }
            pages.push(GalleryPage { items });
        }
        page_offsets.push(item_count);
        let collection: BTreeSet<u32> = domains
            .iter()
            .flat_map(|domain| domain.slots.iter())
            .filter(|slot| **slot != LOCKED_WORD)
            .map(|slot| u32::from(*slot))
            .collect();
        let indexed_ids = unique
            .iter()
            .filter(|id| unlock_key_from_domains(&domains, **id).is_some())
            .count();
        Self {
            pages,
            groups,
            domains,
            issues,
            item_count,
            group_ref_count,
            standalone_count,
            member_count,
            unique_ids: unique.len(),
            indexed_ids,
            collection_count: collection.len(),
            page_offsets,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.item_count == 0
    }

    pub fn item_global(&self, page: usize, position: usize) -> Option<usize> {
        let page_ref = self.pages.get(page)?;
        if position >= page_ref.items.len() {
            return None;
        }
        self.page_offsets.get(page).copied().map(|offset| offset + position)
    }

    /// Resolve a global item index into `(page, position)`.
    pub fn locate(&self, global: usize) -> Option<(usize, usize)> {
        for (page, page_ref) in self.pages.iter().enumerate() {
            let offset = self.page_offsets.get(page).copied().unwrap_or(0);
            let length = page_ref.items.len();
            if global >= offset && global < offset.saturating_add(length) {
                return Some((page, global - offset));
            }
        }
        None
    }

    pub fn item(&self, global: usize) -> Option<&GalleryItem> {
        let (page, position) = self.locate(global)?;
        self.pages.get(page)?.items.get(position)
    }

    /// Collection key of one image id, or `None` when no slot domain maps it.
    pub fn collection_index(&self, image_id: u16) -> Option<u32> {
        unlock_key_from_domains(&self.domains, image_id)
    }

    /// Lock key used for one image id; unmapped ids get a disjoint raw-id key.
    pub fn key_for(&self, image_id: u16) -> u32 {
        unlock_key(&self.domains, image_id)
    }

    /// A gallery entry is unlocked when any member's collection key is set.
    pub fn item_unlocked(&self, item: &GalleryItem, store: &SystemDataStore) -> bool {
        item.keys.iter().any(|key| store.gallery_unlocked(*key))
    }

    pub fn global_unlocked(&self, global: usize, store: &SystemDataStore) -> bool {
        self.item(global)
            .is_some_and(|item| self.item_unlocked(item, store))
    }

    pub fn unlocked_count(&self, store: &SystemDataStore) -> usize {
        self.pages
            .iter()
            .flat_map(|page| page.items.iter())
            .filter(|item| self.item_unlocked(item, store))
            .count()
    }

    /// Unlock every member key of one global entry; returns how many keys were
    /// newly inserted.
    pub fn unlock_entry(&self, global: usize, store: &mut SystemDataStore) -> usize {
        let mut added = 0usize;
        if let Some(item) = self.item(global) {
            for key in &item.keys {
                if store.unlock_gallery(*key) {
                    added = added.saturating_add(1);
                }
            }
        }
        added
    }
}

/// Discovered gallery asset summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalleryDiagnostics {
    pub source: &'static str,
    pub pages: usize,
    pub items: usize,
    pub groups: usize,
    pub refs: usize,
    pub standalone: usize,
    pub members: usize,
    pub unique_ids: usize,
    pub indexed: usize,
    pub collection: usize,
    pub issues: usize,
    pub previews: usize,
    pub preview_missing: usize,
    pub preview_width: u32,
    pub preview_height: u32,
    pub background: bool,
    pub frame: bool,
    pub closed: bool,
    pub cursor: bool,
    pub scroll_marks: usize,
    pub scroll_pieces: usize,
    pub labels: usize,
    pub label_height: u32,
    pub tabs: usize,
    pub tab_height: u32,
    pub pointers: usize,
    pub decorations: usize,
    pub preview_template: bool,
    pub variant_template: bool,
    pub profile_templates: usize,
    pub missing: bool,
    pub fallback: bool,
}

impl Default for GalleryDiagnostics {
    fn default() -> Self {
        Self {
            source: "none",
            pages: 0,
            items: 0,
            groups: 0,
            refs: 0,
            standalone: 0,
            members: 0,
            unique_ids: 0,
            indexed: 0,
            collection: 0,
            issues: 0,
            previews: 0,
            preview_missing: 0,
            preview_width: 0,
            preview_height: 0,
            background: false,
            frame: false,
            closed: false,
            cursor: false,
            scroll_marks: 0,
            scroll_pieces: 0,
            labels: 0,
            label_height: 0,
            tabs: 0,
            tab_height: 0,
            pointers: 0,
            decorations: 0,
            preview_template: false,
            variant_template: false,
            profile_templates: 0,
            missing: true,
            fallback: true,
        }
    }
}

/// Gallery assets, catalog and preview naming.
#[derive(Clone)]
pub struct GalleryPlan {
    pub catalog: GalleryCatalog,
    preview_names: Vec<Option<String>>,
    background: Option<Arc<Image>>,
    frame: Option<Arc<Image>>,
    closed: Option<Arc<Image>>,
    cursor: Option<Arc<Image>>,
    scroll_lr: Option<Arc<Image>>,
    scroll_ud: Option<Arc<Image>>,
    pub diagnostics: GalleryDiagnostics,
}

impl GalleryPlan {
    pub fn empty() -> Self {
        Self {
            catalog: GalleryCatalog::empty(),
            preview_names: Vec::new(),
            background: None,
            frame: None,
            closed: None,
            cursor: None,
            scroll_lr: None,
            scroll_ud: None,
            diagnostics: GalleryDiagnostics::default(),
        }
    }

    pub fn preview_name(&self, global: usize) -> Option<&str> {
        self.preview_names
            .get(global)
            .and_then(|name| name.as_deref())
    }

    pub fn item_unlocked(&self, global: usize, store: &SystemDataStore) -> bool {
        self.catalog.global_unlocked(global, store)
    }

    pub fn grid_metrics(&self, config: &GlobalConfig) -> GalleryGridMetrics {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let cell = if let Some(image) = &self.frame {
            (image.width, image.height)
        } else if let Some(image) = &self.closed {
            (image.width, image.height)
        } else if self.diagnostics.preview_width > 0 && self.diagnostics.preview_height > 0 {
            (
                self.diagnostics.preview_width,
                self.diagnostics.preview_height,
            )
        } else {
            ((base_width / 6).max(1), (base_height / 6).max(1))
        };
        let (cell_width, cell_height) = (cell.0.max(1), cell.1.max(1));
        let header_height = if self.diagnostics.labels > 0 || self.diagnostics.tabs > 0 {
            self.diagnostics
                .label_height
                .max(self.diagnostics.tab_height)
                .min(base_height / 6)
        } else {
            0
        };
        let columns = usize::try_from(base_width / cell_width).unwrap_or(1).max(1);
        let available_height = base_height.saturating_sub(header_height);
        let rows = usize::try_from(available_height / cell_height)
            .unwrap_or(1)
            .max(1);
        let grid_width = u64::from(cell_width) * columns as u64;
        let grid_height = u64::from(cell_height) * rows as u64;
        let left = u64::from(base_width).saturating_sub(grid_width) / 2;
        let top = u64::from(header_height)
            + u64::from(available_height).saturating_sub(grid_height) / 2;
        GalleryGridMetrics {
            cell_width,
            cell_height,
            columns,
            rows,
            header_height,
            grid_left: i32::try_from(left).unwrap_or(i32::MAX),
            grid_top: i32::try_from(top).unwrap_or(i32::MAX),
        }
    }

    pub fn layout(
        &self,
        config: &GlobalConfig,
        state: &GalleryState,
        store: &SystemDataStore,
    ) -> GalleryLayout {
        let metrics = self.grid_metrics(config);
        let page_count = self.catalog.pages.len().max(1);
        let page = state.page.min(page_count.saturating_sub(1));
        let page_items = self.catalog.pages.get(page).map_or(&[][..], |page| {
            page.items.as_slice()
        });
        let item_count = page_items.len();
        let focus = state.focus.min(item_count.saturating_sub(1));
        let total_rows = item_count.div_ceil(metrics.columns.max(1));
        let max_scroll_row = total_rows.saturating_sub(metrics.rows);
        let scroll_row = state.scroll_row.min(max_scroll_row);
        let mut cells = Vec::new();
        for row in 0..metrics.rows {
            let logical_row = scroll_row.saturating_add(row);
            for column in 0..metrics.columns {
                let index = logical_row
                    .saturating_mul(metrics.columns)
                    .saturating_add(column);
                let Some(item) = page_items.get(index) else {
                    continue;
                };
                let Some(global) = self.catalog.item_global(page, index) else {
                    continue;
                };
                let x = metrics.grid_left.saturating_add(
                    i32::try_from(
                        u64::try_from(column)
                            .unwrap_or(0)
                            .saturating_mul(u64::from(metrics.cell_width)),
                    )
                    .unwrap_or(i32::MAX),
                );
                let y = metrics.grid_top.saturating_add(
                    i32::try_from(
                        u64::try_from(row)
                            .unwrap_or(0)
                            .saturating_mul(u64::from(metrics.cell_height)),
                    )
                    .unwrap_or(i32::MAX),
                );
                cells.push(GalleryCell {
                    index,
                    global,
                    rect: GalleryRect {
                        x,
                        y,
                        width: metrics.cell_width,
                        height: metrics.cell_height,
                    },
                    unlocked: self.catalog.item_unlocked(item, store),
                });
            }
        }
        let page_tabs = if self.catalog.pages.len() > 1 {
            let base_width = config.screen.base_width.max(1);
            let margin = (metrics.cell_width / 16).max(1);
            let usable = base_width.saturating_sub(margin.saturating_mul(2)).max(1);
            let width = usable / u32::try_from(self.catalog.pages.len()).unwrap_or(1).max(1);
            let height = metrics.header_height.max(1);
            (0..self.catalog.pages.len())
                .map(|index| {
                    let x = margin.saturating_add(
                        width.saturating_mul(u32::try_from(index).unwrap_or(0)),
                    );
                    GalleryRect {
                        x: i32::try_from(x).unwrap_or(i32::MAX),
                        y: 0,
                        width,
                        height,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let view_global = if state.mode == GalleryMode::View {
            self.catalog.locate(state.view_global).map(|_| state.view_global)
        } else {
            None
        };
        let view_image = view_global
            .and_then(|global| self.catalog.item(global))
            .and_then(|item| {
                item.members
                    .get(state.view_member)
                    .copied()
                    .or_else(|| item.members.first().copied())
            });
        GalleryLayout {
            mode: state.mode,
            page,
            pages: self.catalog.pages.len(),
            items: item_count,
            focus,
            scroll_row,
            max_scroll_row,
            columns: metrics.columns,
            rows: metrics.rows,
            cells,
            page_tabs,
            zoom: state.zoom,
            view_global,
            view_member: state.view_member,
            view_image,
        }
    }

    pub fn summary(&self, config: &GlobalConfig) -> String {
        let size = |image: &Option<Arc<Image>>| {
            image.as_ref().map_or("0x0".to_string(), |image| {
                format!("{}x{}", image.width, image.height)
            })
        };
        let empty_store = SystemDataStore::default();
        let metrics = self.grid_metrics(config);
        let mut max_scroll = 0usize;
        for page in &self.catalog.pages {
            let total_rows = page
                .items
                .len()
                .div_ceil(metrics.columns.max(1));
            max_scroll = max_scroll.max(total_rows.saturating_sub(metrics.rows));
        }
        let layout = self.layout(config, &GalleryState::new(), &empty_store);
        let mut geometry = String::new();
        geometry.push_str(&format!(
            "{}x{}|{}|{}|{}|{}|{}x{}|",
            metrics.cell_width,
            metrics.cell_height,
            metrics.columns,
            metrics.rows,
            metrics.header_height,
            metrics.grid_left,
            metrics.grid_top,
            layout.page_tabs.len()
        ));
        for cell in &layout.cells {
            geometry.push_str(&format!(
                "{}:{}:{},{},{},{};",
                cell.index, cell.global, cell.rect.x, cell.rect.y, cell.rect.width, cell.rect.height
            ));
        }
        for tab in &layout.page_tabs {
            geometry.push_str(&format!(
                "t:{},{},{},{};",
                tab.x, tab.y, tab.width, tab.height
            ));
        }
        let layout_hash = fnv1a64(geometry.as_bytes());
        format!(
            "source={} pages={} items={} groups={} refs={} standalone={} members={} unique_ids={} indexed={} collection={} issues={} previews={} preview={}x{} bg={} frame={} closed={} cursor={} scroll_marks={} scroll_pieces={} labels={} tabs={} pointers={} decorations={} preview_template={} variant_template={} profile_templates={} missing={} fallback={} grid={}x{} capacity={} scrollable={} layout_hash={layout_hash:016x}",
            self.diagnostics.source,
            self.diagnostics.pages,
            self.diagnostics.items,
            self.diagnostics.groups,
            self.diagnostics.refs,
            self.diagnostics.standalone,
            self.diagnostics.members,
            self.diagnostics.unique_ids,
            self.diagnostics.indexed,
            self.diagnostics.collection,
            self.diagnostics.issues,
            self.diagnostics.previews,
            self.diagnostics.preview_width,
            self.diagnostics.preview_height,
            size(&self.background),
            size(&self.frame),
            size(&self.closed),
            size(&self.cursor),
            self.diagnostics.scroll_marks,
            self.diagnostics.scroll_pieces,
            self.diagnostics.labels,
            self.diagnostics.tabs,
            self.diagnostics.pointers,
            self.diagnostics.decorations,
            self.diagnostics.preview_template,
            self.diagnostics.variant_template,
            self.diagnostics.profile_templates,
            self.diagnostics.missing,
            self.diagnostics.fallback,
            metrics.columns,
            metrics.rows,
            metrics.columns.saturating_mul(metrics.rows),
            max_scroll,
        )
    }

    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &GalleryLayout,
        _state: &GalleryState,
        visuals: &GalleryVisuals,
        font: Option<&FontFace>,
    ) {
        if let Some(background) = &self.background {
            draw_image(
                canvas,
                background,
                0,
                0,
                background.width,
                background.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        } else {
            canvas.fill_rect(0, 0, canvas.width, canvas.height, [10, 12, 18, 255]);
        }
        match layout.mode {
            GalleryMode::List => {
                for (index, tab) in layout.page_tabs.iter().enumerate() {
                    let selected = index == layout.page;
                    canvas.fill_rect(
                        tab.x,
                        tab.y,
                        tab.width,
                        tab.height,
                        if selected {
                            [72, 108, 164, 210]
                        } else {
                            [28, 36, 52, 180]
                        },
                    );
                    if let Some(font) = font {
                        font.draw_text(
                            canvas,
                            &format!("{}", index + 1),
                            tab.x + 6,
                            tab.y + 4,
                            [248, 248, 252],
                            1.0,
                        );
                    }
                }
                for cell in &layout.cells {
                    let inset = (cell.rect.width.min(cell.rect.height) / 32).max(1);
                    let inner = GalleryRect {
                        x: cell.rect.x.saturating_add(i32::try_from(inset).unwrap_or(0)),
                        y: cell.rect.y.saturating_add(i32::try_from(inset).unwrap_or(0)),
                        width: cell.rect.width.saturating_sub(inset.saturating_mul(2)),
                        height: cell.rect.height.saturating_sub(inset.saturating_mul(2)),
                    };
                    if cell.unlocked {
                        if let Some(preview) = visuals.previews.get(&cell.global) {
                            let dest = fit_rect(inner, preview.width, preview.height);
                            draw_image(
                                canvas,
                                preview,
                                0,
                                0,
                                preview.width,
                                preview.height,
                                dest.x,
                                dest.y,
                                dest.width,
                                dest.height,
                                1.0,
                            );
                        } else {
                            canvas.fill_rect(
                                inner.x,
                                inner.y,
                                inner.width,
                                inner.height,
                                [22, 30, 44, 200],
                            );
                        }
                    } else if let Some(closed) = &self.closed {
                        draw_image(
                            canvas,
                            closed,
                            0,
                            0,
                            closed.width,
                            closed.height,
                            inner.x,
                            inner.y,
                            inner.width,
                            inner.height,
                            1.0,
                        );
                    } else {
                        canvas.fill_rect(
                            inner.x,
                            inner.y,
                            inner.width,
                            inner.height,
                            [32, 32, 40, 220],
                        );
                    }
                    if let Some(frame) = &self.frame {
                        draw_image(
                            canvas,
                            frame,
                            0,
                            0,
                            frame.width,
                            frame.height,
                            cell.rect.x,
                            cell.rect.y,
                            cell.rect.width,
                            cell.rect.height,
                            1.0,
                        );
                    }
                    if cell.index == layout.focus {
                        if let Some(cursor) = &self.cursor {
                            draw_image(
                                canvas,
                                cursor,
                                0,
                                0,
                                cursor.width,
                                cursor.height,
                                cell.rect.x,
                                cell.rect.y,
                                cell.rect.width,
                                cell.rect.height,
                                1.0,
                            );
                        } else {
                            canvas.fill_rect(
                                cell.rect.x,
                                cell.rect.y,
                                cell.rect.width,
                                cell.rect.height,
                                [255, 255, 255, 36],
                            );
                        }
                    }
                }
                if layout.max_scroll_row > 0
                    && let Some(mark) = &self.scroll_ud
                {
                    let denominator = u32::try_from(layout.max_scroll_row.max(1)).unwrap_or(1);
                    let numerator = u32::try_from(layout.scroll_row).unwrap_or(0);
                    let travel = canvas.height.saturating_sub(mark.height);
                    let y = (u64::from(travel) * u64::from(numerator)
                        / u64::from(denominator.max(1))) as u32;
                    let x = canvas.width.saturating_sub(mark.width.saturating_add(mark.width / 4));
                    draw_image(
                        canvas,
                        mark,
                        0,
                        0,
                        mark.width,
                        mark.height,
                        i32::try_from(x).unwrap_or(i32::MAX),
                        i32::try_from(y).unwrap_or(i32::MAX),
                        mark.width,
                        mark.height,
                        1.0,
                    );
                }
                if layout.pages > 1
                    && let Some(mark) = &self.scroll_lr
                {
                    let y = canvas.height.saturating_sub(mark.height.saturating_add(mark.height / 4));
                    let travel = canvas.width.saturating_sub(mark.width);
                    let pages = u32::try_from(layout.pages.max(1)).unwrap_or(1);
                    let page = u32::try_from(layout.page).unwrap_or(0);
                    let x = if pages > 1 {
                        travel.saturating_mul(page) / (pages - 1)
                    } else {
                        0
                    };
                    draw_image(
                        canvas,
                        mark,
                        0,
                        0,
                        mark.width,
                        mark.height,
                        i32::try_from(x).unwrap_or(i32::MAX),
                        i32::try_from(y).unwrap_or(i32::MAX),
                        mark.width,
                        mark.height,
                        1.0,
                    );
                }
                if let Some(font) = font {
                    let label = format!(
                        "{}/{}",
                        layout.page.saturating_add(1),
                        layout.pages.max(1)
                    );
                    font.draw_text(canvas, &label, 8, 8, [248, 248, 252], 1.0);
                }
            }
            GalleryMode::View => {
                canvas.fill_rect(0, 0, canvas.width, canvas.height, [0, 0, 0, 255]);
                if let Some(full) = &visuals.full {
                    let dest = viewer_dest(
                        canvas.width,
                        canvas.height,
                        full.width,
                        full.height,
                        layout.zoom,
                    );
                    draw_image_clipped(canvas, full, dest);
                } else if let Some(font) = font {
                    font.draw_text(
                        canvas,
                        "missing",
                        canvas.width as i32 / 2 - 24,
                        canvas.height as i32 / 2 - 8,
                        [248, 248, 252],
                        1.0,
                    );
                }
                if let Some(font) = font {
                    let members = layout
                        .view_global
                        .and_then(|global| self.catalog.item(global))
                        .map_or(0, |item| item.members.len())
                        .max(1);
                    let label = format!(
                        "{}% {}/{}",
                        layout.zoom,
                        layout.view_member.min(members.saturating_sub(1)) + 1,
                        members
                    );
                    font.draw_text(canvas, &label, 8, 8, [248, 248, 252], 1.0);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GalleryGridMetrics {
    pub cell_width: u32,
    pub cell_height: u32,
    pub columns: usize,
    pub rows: usize,
    pub header_height: u32,
    pub grid_left: i32,
    pub grid_top: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GalleryRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl GalleryRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        x >= x0 && y >= y0 && x < x0 + f64::from(self.width) && y < y0 + f64::from(self.height)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GalleryCell {
    pub index: usize,
    pub global: usize,
    pub rect: GalleryRect,
    pub unlocked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalleryLayout {
    pub mode: GalleryMode,
    pub page: usize,
    pub pages: usize,
    pub items: usize,
    pub focus: usize,
    pub scroll_row: usize,
    pub max_scroll_row: usize,
    pub columns: usize,
    pub rows: usize,
    pub cells: Vec<GalleryCell>,
    pub page_tabs: Vec<GalleryRect>,
    pub zoom: u32,
    pub view_global: Option<usize>,
    pub view_member: usize,
    pub view_image: Option<u16>,
}

impl GalleryLayout {
    pub fn hit_cell(&self, x: f64, y: f64) -> Option<usize> {
        self.cells.iter().position(|cell| cell.rect.contains(x, y))
    }

    pub fn hit_tab(&self, x: f64, y: f64) -> Option<usize> {
        self.page_tabs
            .iter()
            .position(|tab| tab.contains(x, y))
    }
}

/// Images and decoded previews supplied to the gallery painter.
#[derive(Clone, Default)]
pub struct GalleryVisuals {
    /// Decoded previews keyed by global item index.
    pub previews: BTreeMap<usize, Arc<Image>>,
    /// Decoded full image for the current viewer state.
    pub full: Option<Arc<Image>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GalleryMode {
    List,
    View,
}

impl GalleryMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::View => "view",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GalleryAction {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Cancel,
    PrevPage,
    NextPage,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GalleryOutcome {
    Unchanged,
    Moved,
    Scrolled,
    PageChanged,
    OpenedView { item: usize },
    ViewMemberChanged,
    ViewItemChanged { item: usize },
    ZoomChanged,
    ClosedView,
    Closed,
    Locked { item: usize },
}

impl GalleryOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Moved => "moved",
            Self::Scrolled => "scrolled",
            Self::PageChanged => "page_changed",
            Self::OpenedView { .. } => "opened_view",
            Self::ViewMemberChanged => "view_member_changed",
            Self::ViewItemChanged { .. } => "view_item_changed",
            Self::ZoomChanged => "zoom_changed",
            Self::ClosedView => "closed_view",
            Self::Closed => "closed",
            Self::Locked { .. } => "locked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalleryState {
    pub mode: GalleryMode,
    pub page: usize,
    pub focus: usize,
    pub scroll_row: usize,
    pub zoom: u32,
    pub view_global: usize,
    pub view_member: usize,
    pub opened: usize,
    pub closed_views: usize,
    pub locked_attempts: usize,
    pub switches: usize,
    pub zooms: usize,
    pub moves: usize,
    pub pages_changed: usize,
    pub scrolls: usize,
    pub last_outcome: &'static str,
}

impl Default for GalleryState {
    fn default() -> Self {
        Self::new()
    }
}

impl GalleryState {
    pub fn new() -> Self {
        Self {
            mode: GalleryMode::List,
            page: 0,
            focus: 0,
            scroll_row: 0,
            zoom: 100,
            view_global: 0,
            view_member: 0,
            opened: 0,
            closed_views: 0,
            locked_attempts: 0,
            switches: 0,
            zooms: 0,
            moves: 0,
            pages_changed: 0,
            scrolls: 0,
            last_outcome: "init",
        }
    }

    fn record(&mut self, outcome: GalleryOutcome) -> GalleryOutcome {
        self.last_outcome = outcome.label();
        outcome
    }

    fn page_len(&self, plan: &GalleryPlan, page: usize) -> usize {
        plan.catalog
            .pages
            .get(page)
            .map_or(0, |page| page.items.len())
    }

    fn normalize(&mut self, plan: &GalleryPlan, config: &GlobalConfig) {
        let metrics = plan.grid_metrics(config);
        let pages = plan.catalog.pages.len();
        if pages == 0 {
            self.page = 0;
            self.focus = 0;
            self.scroll_row = 0;
            return;
        }
        self.page = self.page.min(pages - 1);
        let len = self.page_len(plan, self.page);
        if len == 0 {
            self.focus = 0;
        } else {
            self.focus = self.focus.min(len - 1);
        }
        let total_rows = len.div_ceil(metrics.columns.max(1));
        let max_scroll = total_rows.saturating_sub(metrics.rows);
        self.scroll_row = self.scroll_row.min(max_scroll);
    }

    fn ensure_focus_visible(&mut self, plan: &GalleryPlan, config: &GlobalConfig) {
        let metrics = plan.grid_metrics(config);
        let row = self.focus / metrics.columns.max(1);
        if row < self.scroll_row {
            self.scroll_row = row;
        } else if row >= self.scroll_row.saturating_add(metrics.rows) {
            self.scroll_row = row.saturating_add(1).saturating_sub(metrics.rows);
        }
        let len = self.page_len(plan, self.page);
        let total_rows = len.div_ceil(metrics.columns.max(1));
        let max_scroll = total_rows.saturating_sub(metrics.rows);
        self.scroll_row = self.scroll_row.min(max_scroll);
    }

    fn switch_page(
        &mut self,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        target: usize,
    ) -> GalleryOutcome {
        let pages = plan.catalog.pages.len();
        if pages == 0 {
            return GalleryOutcome::Unchanged;
        }
        let target = target.min(pages - 1);
        if target == self.page {
            return GalleryOutcome::Unchanged;
        }
        self.page = target;
        self.focus = 0;
        self.scroll_row = 0;
        self.pages_changed = self.pages_changed.saturating_add(1);
        let _ = (plan, config);
        GalleryOutcome::PageChanged
    }

    fn switch_unlocked(
        &mut self,
        plan: &GalleryPlan,
        store: &SystemDataStore,
        forward: bool,
    ) -> Option<usize> {
        let total = plan.catalog.item_count;
        if total == 0 {
            return None;
        }
        let mut candidate = self.view_global;
        for _ in 0..total {
            candidate = if forward {
                candidate.saturating_add(1) % total
            } else if candidate == 0 {
                total - 1
            } else {
                candidate - 1
            };
            if plan.catalog.global_unlocked(candidate, store) {
                if candidate != self.view_global {
                    return Some(candidate);
                }
                return None;
            }
        }
        None
    }

    fn open_view(&mut self, plan: &GalleryPlan, store: &SystemDataStore) -> GalleryOutcome {
        let Some(global) = plan.catalog.item_global(self.page, self.focus) else {
            return GalleryOutcome::Unchanged;
        };
        if !plan.catalog.global_unlocked(global, store) {
            self.locked_attempts = self.locked_attempts.saturating_add(1);
            return self.record(GalleryOutcome::Locked { item: global });
        }
        self.mode = GalleryMode::View;
        self.view_global = global;
        self.view_member = 0;
        self.zoom = 100;
        self.opened = self.opened.saturating_add(1);
        self.record(GalleryOutcome::OpenedView { item: global })
    }

    pub fn handle_key(
        &mut self,
        key: &str,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        store: &SystemDataStore,
    ) -> GalleryOutcome {
        let action = match key {
            "ArrowUp" | "KeyW" => Some(GalleryAction::Up),
            "ArrowDown" | "KeyS" => Some(GalleryAction::Down),
            "ArrowLeft" | "KeyA" => Some(GalleryAction::Left),
            "ArrowRight" | "KeyD" => Some(GalleryAction::Right),
            "Enter" | "Space" => Some(GalleryAction::Confirm),
            "Escape" | "Backspace" => Some(GalleryAction::Cancel),
            "PageUp" => Some(GalleryAction::PrevPage),
            "PageDown" | "Tab" => Some(GalleryAction::NextPage),
            "Equal" | "NumpadAdd" | "+" => Some(GalleryAction::ZoomIn),
            "Minus" | "NumpadSubtract" | "-" => Some(GalleryAction::ZoomOut),
            "Digit0" | "Numpad0" | "KeyZ" => Some(GalleryAction::ZoomReset),
            _ => None,
        };
        match action {
            Some(action) => self.handle_action(action, plan, config, store),
            None => GalleryOutcome::Unchanged,
        }
    }

    pub fn handle_action(
        &mut self,
        action: GalleryAction,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        store: &SystemDataStore,
    ) -> GalleryOutcome {
        self.normalize(plan, config);
        match self.mode {
            GalleryMode::List => self.handle_list_action(action, plan, config, store),
            GalleryMode::View => self.handle_view_action(action, plan, config, store),
        }
    }

    fn handle_list_action(
        &mut self,
        action: GalleryAction,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        store: &SystemDataStore,
    ) -> GalleryOutcome {
        let metrics = plan.grid_metrics(config);
        let columns = metrics.columns.max(1);
        let pages = plan.catalog.pages.len();
        let len = self.page_len(plan, self.page);
        let outcome = match action {
            GalleryAction::Cancel => return self.record(GalleryOutcome::Closed),
            GalleryAction::Confirm => return self.open_view(plan, store),
            GalleryAction::PrevPage => {
                if pages <= 1 || self.page == 0 {
                    return self.record(GalleryOutcome::Unchanged);
                }
                self.switch_page(plan, config, self.page - 1)
            }
            GalleryAction::NextPage => {
                if pages <= 1 {
                    return self.record(GalleryOutcome::Unchanged);
                }
                self.switch_page(plan, config, (self.page + 1) % pages)
            }
            GalleryAction::WheelUp | GalleryAction::WheelDown => {
                let rows_total = len.div_ceil(columns);
                let max_scroll = rows_total.saturating_sub(metrics.rows);
                let before = self.scroll_row;
                if matches!(action, GalleryAction::WheelUp) {
                    self.scroll_row = self.scroll_row.saturating_sub(1);
                } else {
                    self.scroll_row = self.scroll_row.saturating_add(1).min(max_scroll);
                }
                if self.scroll_row != before {
                    self.scrolls = self.scrolls.saturating_add(1);
                    GalleryOutcome::Scrolled
                } else {
                    GalleryOutcome::Unchanged
                }
            }
            GalleryAction::ZoomIn
            | GalleryAction::ZoomOut
            | GalleryAction::ZoomReset => GalleryOutcome::Unchanged,
            GalleryAction::Left => {
                if len == 0 {
                    return self.record(GalleryOutcome::Unchanged);
                }
                if !self.focus.is_multiple_of(columns) {
                    self.focus -= 1;
                    self.moves = self.moves.saturating_add(1);
                    GalleryOutcome::Moved
                } else if self.page > 0 {
                    let target = self.page - 1;
                    self.page = target;
                    self.focus = self.page_len(plan, target).saturating_sub(1);
                    self.scroll_row = 0;
                    self.pages_changed = self.pages_changed.saturating_add(1);
                    GalleryOutcome::PageChanged
                } else {
                    GalleryOutcome::Unchanged
                }
            }
            GalleryAction::Right => {
                if len == 0 {
                    return self.record(GalleryOutcome::Unchanged);
                }
                if self.focus.saturating_add(1) < len {
                    self.focus += 1;
                    self.moves = self.moves.saturating_add(1);
                    GalleryOutcome::Moved
                } else if self.page.saturating_add(1) < pages {
                    self.page += 1;
                    self.focus = 0;
                    self.scroll_row = 0;
                    self.pages_changed = self.pages_changed.saturating_add(1);
                    GalleryOutcome::PageChanged
                } else {
                    GalleryOutcome::Unchanged
                }
            }
            GalleryAction::Up => {
                if len == 0 || self.focus < columns {
                    return self.record(GalleryOutcome::Unchanged);
                }
                self.focus -= columns;
                self.moves = self.moves.saturating_add(1);
                GalleryOutcome::Moved
            }
            GalleryAction::Down => {
                if len == 0 {
                    return self.record(GalleryOutcome::Unchanged);
                }
                if self.focus.saturating_add(columns) < len {
                    self.focus += columns;
                    self.moves = self.moves.saturating_add(1);
                    GalleryOutcome::Moved
                } else {
                    GalleryOutcome::Unchanged
                }
            }
        };
        if matches!(outcome, GalleryOutcome::Moved) {
            self.ensure_focus_visible(plan, config);
        }
        self.record(outcome)
    }

    fn handle_view_action(
        &mut self,
        action: GalleryAction,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        store: &SystemDataStore,
    ) -> GalleryOutcome {
        let _ = config;
        let total = plan.catalog.item_count;
        match action {
            GalleryAction::Cancel => {
                self.mode = GalleryMode::List;
                self.zoom = 100;
                self.closed_views = self.closed_views.saturating_add(1);
                self.record(GalleryOutcome::ClosedView)
            }
            GalleryAction::ZoomIn => {
                let next = ZOOM_LEVELS
                    .iter()
                    .copied()
                    .find(|level| *level > self.zoom);
                match next {
                    Some(level) => {
                        self.zoom = level;
                        self.zooms = self.zooms.saturating_add(1);
                        self.record(GalleryOutcome::ZoomChanged)
                    }
                    None => self.record(GalleryOutcome::Unchanged),
                }
            }
            GalleryAction::ZoomOut => {
                let previous = ZOOM_LEVELS
                    .iter()
                    .copied()
                    .rev()
                    .find(|level| *level < self.zoom);
                match previous {
                    Some(level) => {
                        self.zoom = level;
                        self.zooms = self.zooms.saturating_add(1);
                        self.record(GalleryOutcome::ZoomChanged)
                    }
                    None => self.record(GalleryOutcome::Unchanged),
                }
            }
            GalleryAction::ZoomReset => {
                if self.zoom == 100 {
                    self.record(GalleryOutcome::Unchanged)
                } else {
                    self.zoom = 100;
                    self.zooms = self.zooms.saturating_add(1);
                    self.record(GalleryOutcome::ZoomChanged)
                }
            }
            GalleryAction::WheelUp => self.handle_view_action(
                GalleryAction::ZoomIn,
                plan,
                config,
                store,
            ),
            GalleryAction::WheelDown => self.handle_view_action(
                GalleryAction::ZoomOut,
                plan,
                config,
                store,
            ),
            GalleryAction::Left | GalleryAction::Right => {
                let forward = matches!(action, GalleryAction::Right);
                let item = plan.catalog.item(self.view_global);
                let members = item.map_or(0, |item| item.members.len());
                if members > 1 {
                    self.view_member = if forward {
                        (self.view_member + 1) % members
                    } else if self.view_member == 0 {
                        members - 1
                    } else {
                        self.view_member - 1
                    };
                    self.switches = self.switches.saturating_add(1);
                    return self.record(GalleryOutcome::ViewMemberChanged);
                }
                self.switch_view_item(plan, store, forward)
            }
            GalleryAction::Up | GalleryAction::Down => {
                let forward = matches!(action, GalleryAction::Down);
                self.switch_view_item(plan, store, forward)
            }
            GalleryAction::Confirm
            | GalleryAction::PrevPage
            | GalleryAction::NextPage => {
                let _ = total;
                self.record(GalleryOutcome::Unchanged)
            }
        }
    }

    fn switch_view_item(
        &mut self,
        plan: &GalleryPlan,
        store: &SystemDataStore,
        forward: bool,
    ) -> GalleryOutcome {
        match self.switch_unlocked(plan, store, forward) {
            Some(global) => {
                self.view_global = global;
                self.view_member = 0;
                self.switches = self.switches.saturating_add(1);
                self.record(GalleryOutcome::ViewItemChanged { item: global })
            }
            None => self.record(GalleryOutcome::Unchanged),
        }
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        layout: &GalleryLayout,
        plan: &GalleryPlan,
        config: &GlobalConfig,
        _store: &SystemDataStore,
    ) -> GalleryOutcome {
        self.normalize(plan, config);
        if self.mode != GalleryMode::List {
            return GalleryOutcome::Unchanged;
        }
        if let Some(tab) = layout.hit_tab(f64::from(x), f64::from(y)) {
            let outcome = self.switch_page(plan, config, tab);
            return self.record(outcome);
        }
        if let Some(index) = layout.hit_cell(f64::from(x), f64::from(y)) {
            let Some(cell) = layout.cells.get(index).copied() else {
                return GalleryOutcome::Unchanged;
            };
            if let Some((page, position)) = plan.catalog.locate(cell.global) {
                self.page = page;
                self.focus = position;
                self.ensure_focus_visible(plan, config);
            }
            if cell.unlocked {
                self.mode = GalleryMode::View;
                self.view_global = cell.global;
                self.view_member = 0;
                self.zoom = 100;
                self.opened = self.opened.saturating_add(1);
                return self.record(GalleryOutcome::OpenedView {
                    item: cell.global,
                });
            }
            self.locked_attempts = self.locked_attempts.saturating_add(1);
            return self.record(GalleryOutcome::Locked {
                item: cell.global,
            });
        }
        self.record(GalleryOutcome::Unchanged)
    }
}

/// Locate a decoded preview image for the visible rows of the current page.
pub fn visible_preview_globals(layout: &GalleryLayout) -> Vec<usize> {
    layout.cells.iter().map(|cell| cell.global).collect()
}

/// Resolve the full image id the viewer state displays.
pub fn view_image_id(plan: &GalleryPlan, state: &GalleryState) -> Option<u16> {
    let item = plan.catalog.item(state.view_global)?;
    item.members
        .get(state.view_member)
        .copied()
        .or_else(|| item.members.first().copied())
}

fn fit_rect(area: GalleryRect, image_width: u32, image_height: u32) -> GalleryRect {
    if image_width == 0 || image_height == 0 || area.width == 0 || area.height == 0 {
        return GalleryRect {
            x: area.x,
            y: area.y,
            width: 0,
            height: 0,
        };
    }
    let width_limited = u64::from(area.width) * u64::from(image_height)
        <= u64::from(area.height) * u64::from(image_width);
    let (width, height) = if width_limited {
        (
            area.width,
            u32::try_from(
                u64::from(area.width) * u64::from(image_height) / u64::from(image_width),
            )
            .unwrap_or(area.height),
        )
    } else {
        (
            u32::try_from(
                u64::from(area.height) * u64::from(image_width) / u64::from(image_height),
            )
            .unwrap_or(area.width),
            area.height,
        )
    };
    GalleryRect {
        x: area
            .x
            .saturating_add(i32::try_from(area.width.saturating_sub(width) / 2).unwrap_or(0)),
        y: area
            .y
            .saturating_add(i32::try_from(area.height.saturating_sub(height) / 2).unwrap_or(0)),
        width,
        height,
    }
}

fn viewer_dest(
    canvas_width: u32,
    canvas_height: u32,
    image_width: u32,
    image_height: u32,
    zoom: u32,
) -> GalleryRect {
    let fit = fit_rect(
        GalleryRect {
            x: 0,
            y: 0,
            width: canvas_width,
            height: canvas_height,
        },
        image_width,
        image_height,
    );
    let zoom = zoom.max(1);
    let width = u32::try_from(u64::from(fit.width) * u64::from(zoom) / 100)
        .unwrap_or(u32::MAX)
        .max(1);
    let height = u32::try_from(u64::from(fit.height) * u64::from(zoom) / 100)
        .unwrap_or(u32::MAX)
        .max(1);
    GalleryRect {
        x: i32::try_from(canvas_width.saturating_sub(width) / 2).unwrap_or(i32::MAX),
        y: i32::try_from(canvas_height.saturating_sub(height) / 2).unwrap_or(i32::MAX),
        width,
        height,
    }
}

fn draw_image_clipped(canvas: &mut Canvas, image: &Arc<Image>, dest: GalleryRect) {
    let canvas_width = i32::try_from(canvas.width).unwrap_or(i32::MAX);
    let canvas_height = i32::try_from(canvas.height).unwrap_or(i32::MAX);
    let x0 = dest.x.max(0);
    let y0 = dest.y.max(0);
    let x1 = dest
        .x
        .saturating_add(i32::try_from(dest.width).unwrap_or(i32::MAX))
        .min(canvas_width);
    let y1 = dest
        .y
        .saturating_add(i32::try_from(dest.height).unwrap_or(i32::MAX))
        .min(canvas_height);
    if x1 <= x0 || y1 <= y0 || dest.width == 0 || dest.height == 0 {
        return;
    }
    let to_u32 = |value: i32| u32::try_from(value).unwrap_or(0);
    let clip_x = to_u32(x0.saturating_sub(dest.x));
    let clip_y = to_u32(y0.saturating_sub(dest.y));
    let clip_w = to_u32(x1 - x0);
    let clip_h = to_u32(y1 - y0);
    let src_x = u32::try_from(
        u64::from(clip_x) * u64::from(image.width) / u64::from(dest.width.max(1)),
    )
    .unwrap_or(0)
    .min(image.width.saturating_sub(1));
    let src_y = u32::try_from(
        u64::from(clip_y) * u64::from(image.height) / u64::from(dest.height.max(1)),
    )
    .unwrap_or(0)
    .min(image.height.saturating_sub(1));
    let src_w = u32::try_from(
        u64::from(clip_w) * u64::from(image.width) / u64::from(dest.width.max(1)),
    )
    .unwrap_or(image.width)
    .max(1)
    .min(image.width.saturating_sub(src_x));
    let src_h = u32::try_from(
        u64::from(clip_h) * u64::from(image.height) / u64::from(dest.height.max(1)),
    )
    .unwrap_or(image.height)
    .max(1)
    .min(image.height.saturating_sub(src_y));
    draw_image(
        canvas,
        image,
        src_x,
        src_y,
        src_w,
        src_h,
        x0,
        y0,
        clip_w,
        clip_h,
        1.0,
    );
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NameTemplate {
    text: String,
    parts: Vec<String>,
    widths: Vec<usize>,
}

impl NameTemplate {
    fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let mut parts = Vec::new();
        let mut widths = Vec::new();
        let mut literal_start = 0usize;
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            if bytes[cursor] != b'%' {
                cursor += 1;
                continue;
            }
            let conversion_start = cursor;
            cursor += 1;
            if cursor < bytes.len() && bytes[cursor] == b'0' {
                cursor += 1;
            }
            let width_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            let width_str = text.get(width_start..cursor)?;
            if cursor >= bytes.len() || bytes[cursor] != b'd' {
                return None;
            }
            cursor += 1;
            let width = if width_str.is_empty() {
                0
            } else {
                width_str.parse::<usize>().ok()?
            };
            parts.push(text.get(literal_start..conversion_start)?.to_string());
            widths.push(width);
            literal_start = cursor;
        }
        parts.push(text.get(literal_start..)?.to_string());
        Some(Self {
            text: text.to_string(),
            parts,
            widths,
        })
    }

    fn format(&self, values: &[u32]) -> Option<String> {
        if values.len() != self.widths.len() || self.parts.len() != self.widths.len() + 1 {
            return None;
        }
        let mut out = String::new();
        for (index, width) in self.widths.iter().enumerate() {
            out.push_str(self.parts.get(index)?);
            let value = values.get(index)?;
            let formatted = if *width == 0 {
                value.to_string()
            } else {
                format!("{:0width$}", value, width = *width)
            };
            out.push_str(&formatted);
        }
        out.push_str(self.parts.last()?);
        Some(out)
    }

    fn prefix(&self) -> String {
        self.parts.first().cloned().unwrap_or_default()
    }
}

fn gallery_template_candidate(lower: &str) -> bool {
    lower.contains("gallery")
        || lower.contains("cgmode")
        || lower.contains("extra_cg")
        || lower.contains("cgmode_ch")
}

fn select_templates(
    profile: Option<&EngineProfile>,
) -> (Option<NameTemplate>, Option<NameTemplate>, usize) {
    let templates = profile.map(|profile| profile.templates()).unwrap_or(&[]);
    let mut preview: Option<NameTemplate> = None;
    let mut variants: Vec<NameTemplate> = Vec::new();
    let mut count = 0usize;
    for text in templates {
        let lower = text.to_ascii_lowercase();
        if gallery_template_candidate(&lower) {
            count = count.saturating_add(1);
        }
        let Some(parsed) = NameTemplate::parse(text) else {
            continue;
        };
        if parsed.widths == [2, 3]
            && lower.contains("_ch")
            && (lower.contains("cg") || lower.contains("gallery"))
        {
            let replace = match &preview {
                None => true,
                Some(current) => {
                    let current_lower = current.text.to_ascii_lowercase();
                    lower.contains("gallery") && !current_lower.contains("gallery")
                        || (lower.contains("gallery") == current_lower.contains("gallery")
                            && parsed.text < current.text)
                }
            };
            if replace {
                preview = Some(parsed);
            }
        } else if parsed.widths == [2, 3, 2] {
            variants.push(parsed);
        }
    }
    let variant = preview.as_ref().and_then(|preview| {
        let prefix = preview.prefix();
        variants
            .into_iter()
            .filter(|candidate| candidate.prefix() == prefix)
            .min_by(|left, right| left.text.cmp(&right.text))
    });
    (preview, variant, count)
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn rank(base: &str, base_width: u32) -> i32 {
    let width = match base.rsplit('_').next() {
        Some(token) => match token.parse::<u32>() {
            Ok(width) if width == base_width => 3,
            Ok(_) => 0,
            Err(_) => 1,
        },
        None => 1,
    };
    let language = match base.rsplit('_').next() {
        Some("en" | "zc" | "cn" | "ja") => -2,
        _ => 0,
    };
    width + language
}

fn prefer(score: i32, base: &str, current: Option<(i32, &str)>) -> bool {
    match current {
        None => true,
        Some((current_score, current_base)) => {
            score > current_score || (score == current_score && base < current_base)
        }
    }
}

fn load_catalog(
    index: &ResourceIndex,
    names: &[String],
    lower_names: &HashMap<String, String>,
) -> (GalleryCatalog, GallerySource) {
    let mut candidates: Vec<(GallerySource, String)> = Vec::new();
    for wanted in ["_cggallery", "_cgmode"] {
        let source = if wanted == "_cggallery" {
            GallerySource::Gallery
        } else {
            GallerySource::Mode
        };
        if let Some(actual) = lower_names.get(wanted) {
            candidates.push((source, actual.clone()));
            continue;
        }
        if let Some(actual) = names
            .iter()
            .find(|name| base_lower(name) == *wanted)
            .cloned()
        {
            candidates.push((source, actual));
        }
    }
    candidates.sort_by_key(|(source, _)| match source {
        GallerySource::Gallery => 0u8,
        GallerySource::Mode => 1u8,
        GallerySource::None => 2u8,
    });
    for (source, name) in candidates {
        let Ok(bytes) = index.entry_bytes(&name) else {
            continue;
        };
        let Ok(table) = param::parse_entry(0, Some(&name), &bytes) else {
            continue;
        };
        if let ParamPayload::CgTable(cg) = &table.payload {
            let catalog = GalleryCatalog::from_cg_table(cg);
            return (catalog, source);
        }
    }
    (GalleryCatalog::empty(), GallerySource::None)
}

fn is_gallery_role_name(base: &str) -> bool {
    base.starts_with("cgm_")
        || base.starts_with("cgmode")
        || base.starts_with("ex_cg")
        || base.starts_with("extra_")
        || base.starts_with("ig_")
        || base.contains("gallery")
        || (base.starts_with("cg_")
            && ["closed", "cursor", "scroll_mark", "frame", "shadow"]
                .iter()
                .any(|role| base.contains(role)))
}

fn offer_role(current: &mut Option<(i32, String)>, score: i32, base: &str) -> bool {
    if prefer(score, base, current.as_ref().map(|(score, name)| (*score, name.as_str()))) {
        *current = Some((score, base.to_string()));
        return true;
    }
    false
}

pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> GalleryPlan {
    let base_width = config.screen.base_width.max(1);
    let mut lower_names: HashMap<String, String> = HashMap::new();
    for name in names {
        lower_names
            .entry(base_lower(name))
            .or_insert_with(|| name.clone());
    }
    let (catalog, source) = load_catalog(index, names, &lower_names);
    let (preview_template, variant_template, profile_templates) = select_templates(profile);
    let preview_prefix = preview_template
        .as_ref()
        .map(|template| template.prefix().to_ascii_lowercase())
        .unwrap_or_default();
    let mut preview_names: Vec<Option<String>> = vec![None; catalog.item_count];
    let mut previews = 0usize;
    let mut preview_missing = 0usize;
    let mut preview_width = 0u32;
    let mut preview_height = 0u32;
    if let Some(template) = &preview_template {
        for (page_index, page) in catalog.pages.iter().enumerate() {
            let page_number = u32::try_from(page_index + 1).unwrap_or(u32::MAX);
            for position in 0..page.items.len() {
                let Some(global) = catalog.item_global(page_index, position) else {
                    continue;
                };
                let Some(item_number) = u32::try_from(position + 1).ok() else {
                    preview_missing = preview_missing.saturating_add(1);
                    continue;
                };
                let Some(formatted) = template.format(&[page_number, item_number]) else {
                    preview_missing = preview_missing.saturating_add(1);
                    continue;
                };
                let lower = formatted.to_ascii_lowercase();
                let actual = lower_names.get(&lower).cloned();
                let valid = actual.as_ref().is_some_and(|name| {
                    index.image_size(name).is_some_and(|(w, h)| w > 0 && h > 0)
                });
                if valid {
                    if preview_width == 0
                        && let Some(name) = actual.as_ref()
                        && let Some((width, height)) = index.image_size(name)
                    {
                        preview_width = width;
                        preview_height = height;
                    }
                    if let Some(slot) = preview_names.get_mut(global) {
                        *slot = actual;
                    }
                    previews = previews.saturating_add(1);
                } else {
                    preview_missing = preview_missing.saturating_add(1);
                }
            }
        }
    } else {
        preview_missing = catalog.item_count;
    }

    let mut bg_best: Option<(i32, String)> = None;
    let mut frame_best: Option<(i32, String)> = None;
    let mut closed_best: Option<(i32, String)> = None;
    let mut cursor_best: Option<(i32, String)> = None;
    let mut lr_best: Option<(i32, String)> = None;
    let mut ud_best: Option<(i32, String)> = None;
    let mut scroll_marks = 0usize;
    let mut scroll_pieces = 0usize;
    let mut labels = 0usize;
    let mut label_height = 0u32;
    let mut tabs = 0usize;
    let mut tab_height = 0u32;
    let mut pointers = 0usize;
    let mut decorations = 0usize;
    for name in names {
        let base = base_lower(name);
        if !preview_prefix.is_empty() && base.starts_with(&preview_prefix) {
            continue;
        }
        if !is_gallery_role_name(&base) {
            continue;
        }
        let Some((_width, height)) = index.image_size(name).filter(|(w, h)| *w > 0 && *h > 0)
        else {
            continue;
        };
        let score = rank(&base, base_width);
        if base.contains("scroll_mark") {
            scroll_marks = scroll_marks.saturating_add(1);
            if base.contains("lr") {
                offer_role(&mut lr_best, score, &base);
            } else if base.contains("ud") {
                offer_role(&mut ud_best, score, &base);
            }
        } else if base.contains("scroll") {
            scroll_pieces = scroll_pieces.saturating_add(1);
        } else if base.contains("bg") {
            offer_role(&mut bg_best, score, &base);
        } else if base.contains("tab") && base.contains("cursor") {
            decorations = decorations.saturating_add(1);
        } else if base.contains("tab") {
            tabs = tabs.saturating_add(1);
            tab_height = tab_height.max(height);
        } else if base.contains("cursor") {
            offer_role(&mut cursor_best, score, &base);
        } else if base.contains("closed") || base.contains("close") {
            offer_role(&mut closed_best, score, &base);
        } else if base.contains("frame") {
            offer_role(&mut frame_best, score, &base);
        } else if base.contains("name") {
            labels = labels.saturating_add(1);
            label_height = label_height.max(height);
        } else if base.contains("_pt") || base.ends_with("pt") || base.contains("point") {
            pointers = pointers.saturating_add(1);
        } else {
            decorations = decorations.saturating_add(1);
        }
    }
    let decode_best = |best: Option<(i32, String)>| -> Option<Arc<Image>> {
        let (_, base) = best?;
        let actual = lower_names.get(&base)?;
        index.image(actual).ok()
    };
    // Resolve selected role names into decoded images. The lower-case lookup
    // map already holds the configured language/resolution variant.
    let background = decode_best(bg_best);
    let frame = decode_best(frame_best);
    let closed = decode_best(closed_best);
    let cursor = decode_best(cursor_best);
    let scroll_lr = decode_best(lr_best);
    let scroll_ud = decode_best(ud_best);
    let missing = catalog.item_count == 0 || previews == 0;
    let fallback = background.is_none() && frame.is_none() && closed.is_none();
    let diagnostics = GalleryDiagnostics {
        source: source.label(),
        pages: catalog.pages.len(),
        items: catalog.item_count,
        groups: catalog.groups.len(),
        refs: catalog.group_ref_count,
        standalone: catalog.standalone_count,
        members: catalog.member_count,
        unique_ids: catalog.unique_ids,
        indexed: catalog.indexed_ids,
        collection: catalog.collection_count,
        issues: catalog.issues,
        previews,
        preview_missing,
        preview_width,
        preview_height,
        background: background.is_some(),
        frame: frame.is_some(),
        closed: closed.is_some(),
        cursor: cursor.is_some(),
        scroll_marks,
        scroll_pieces,
        labels,
        label_height,
        tabs,
        tab_height,
        pointers,
        decorations,
        preview_template: preview_template.is_some(),
        variant_template: variant_template.is_some(),
        profile_templates,
        missing,
        fallback,
    };
    GalleryPlan {
        catalog,
        preview_names,
        background,
        frame,
        closed,
        cursor,
        scroll_lr,
        scroll_ud,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::param::{CgDomain as ParamDomain, CgGroup as ParamGroup, CgPage as ParamPage};
    use crate::profile::ResourceIndex;
    use crate::scene::canvas::Canvas;
    use crate::scene::capture::frame_hash;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-gallery-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn table_bytes(table: &CgTable) -> Vec<u8> {
        let mut words: Vec<u16> = table.header.to_vec();
        for page in &table.pages {
            words.push(u16::try_from(page.entries.len()).unwrap_or(0));
            words.extend_from_slice(&page.entries);
            words.extend_from_slice(&page.aux);
        }
        words.push(u16::try_from(table.groups.len()).unwrap_or(0));
        for group in &table.groups {
            words.push(u16::try_from(group.ids.len()).unwrap_or(0));
            words.extend_from_slice(&group.ids);
        }
        for domain in &table.domains {
            words.push(domain.id_start);
            words.push(domain.tag);
            words.push(u16::try_from(domain.slots.len()).unwrap_or(0));
            words.extend_from_slice(&domain.slots);
        }
        let mut out = Vec::with_capacity(words.len() * 2);
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn cg_table(
        pages: Vec<ParamPage>,
        groups: Vec<ParamGroup>,
        domains: Vec<ParamDomain>,
    ) -> CgTable {
        let count = u16::try_from(pages.len()).unwrap_or(0);
        CgTable {
            header: [0, 0, 0, count, count],
            pages,
            groups,
            domains,
        }
    }

    fn fixture_plan(
        tag: &str,
        table: &CgTable,
        entries: &[(&str, Vec<u8>)],
        templates: &[&str],
        frame: (u16, u16),
    ) -> GalleryPlan {
        let root = temp_root(tag);
        let mut package_entries: Vec<(&str, Vec<u8>)> =
            vec![("_cggallery", table_bytes(table))];
        package_entries.extend(entries.iter().map(|(name, bytes)| (*name, bytes.clone())));
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 1,
            subdir: None,
            entries: package_entries
                .into_iter()
                .map(|(name, data)| PakEntry::new(name, data))
                .collect(),
        });
        let image_dir = root.join("image");
        fs::create_dir_all(&image_dir).expect("image dir");
        fs::write(image_dir.join("DATA.PAK"), bytes).expect("package");
        let index = ResourceIndex::open(&root).expect("index opens");
        let config = GlobalConfig::with_frame(u32::from(frame.0), u32::from(frame.1));
        let profile = EngineProfile::fixture_gallery_profile(templates);
        let names = config.select_ui_names(&index);
        discover_with_names(&index, &names, &config, Some(&profile))
    }

    fn preview_entries(pages: &[usize], width: u16, height: u16) -> Vec<(String, Vec<u8>)> {
        let mut entries = Vec::new();
        for (page_index, count) in pages.iter().enumerate() {
            for item in 0..*count {
                entries.push((
                    format!("CGTEST_CH{:02}_{:03}", page_index + 1, item + 1),
                    solid(width, height, [40, 80, 120, 255]),
                ));
            }
        }
        entries
    }

    fn owned(names: &[(String, Vec<u8>)]) -> Vec<(&str, Vec<u8>)> {
        names
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.clone()))
            .collect()
    }

    fn sample_table() -> CgTable {
        cg_table(
            vec![
                ParamPage {
                    entries: vec![100, 0xFFFF, 102],
                    aux: vec![0, 0, 0],
                },
                ParamPage {
                    entries: vec![103, 104],
                    aux: vec![0, 0],
                },
            ],
            vec![ParamGroup {
                ids: vec![101, 105],
            }],
            vec![ParamDomain {
                id_start: 100,
                tag: 0,
                slots: vec![0, 1, 2, 3, 4, 5],
            }],
        )
    }

    #[test]
    fn gallery_locks_and_layout_follow_data() {
        let table_a = sample_table();
        let preview_a = preview_entries(&[3, 2], 64, 36);
        let mut entries_a = preview_a.clone();
        entries_a.extend([
            ("extra_bg".to_string(), solid(640, 360, [12, 18, 24, 255])),
            ("extra_closed".to_string(), solid(80, 50, [90, 30, 30, 255])),
            ("extra_cursor".to_string(), solid(84, 54, [240, 240, 240, 255])),
            ("extra_name00".to_string(), solid(200, 20, [200, 200, 200, 255])),
            ("extra_scroll_mark_UD".to_string(), solid(16, 16, [255, 255, 255, 255])),
            ("extra_pt".to_string(), solid(24, 24, [180, 180, 180, 255])),
        ]);
        let plan_a = fixture_plan(
            "data-a",
            &table_a,
            &owned(&entries_a),
            &["cgtest_ch%02d_%03d", "cgtest_ch%02d_%03d_%02d"],
            (640, 360),
        );
        assert!(!plan_a.diagnostics.missing);
        assert_eq!(plan_a.diagnostics.source, "gallery");
        assert_eq!(plan_a.diagnostics.pages, 2);
        assert_eq!(plan_a.diagnostics.items, 5);
        assert_eq!(plan_a.diagnostics.groups, 1);
        assert_eq!(plan_a.diagnostics.refs, 1);
        assert_eq!(plan_a.diagnostics.standalone, 4);
        assert_eq!(plan_a.diagnostics.members, 6);
        assert_eq!(plan_a.diagnostics.unique_ids, 6);
        assert_eq!(plan_a.diagnostics.indexed, 6);
        assert_eq!(plan_a.diagnostics.collection, 6);
        assert_eq!(plan_a.diagnostics.previews, 5);
        assert_eq!(plan_a.diagnostics.preview_missing, 0);
        assert_eq!(plan_a.diagnostics.preview_width, 64);
        assert_eq!(plan_a.diagnostics.preview_height, 36);
        assert!(plan_a.diagnostics.background);
        assert!(plan_a.diagnostics.closed);
        assert!(plan_a.diagnostics.cursor);
        assert_eq!(plan_a.diagnostics.scroll_marks, 1);
        assert_eq!(plan_a.diagnostics.pointers, 1);
        assert!(plan_a.diagnostics.preview_template);
        assert!(plan_a.diagnostics.variant_template);
        assert_eq!(plan_a.preview_name(0), Some("CGTEST_CH01_001"));
        assert_eq!(plan_a.preview_name(1), Some("CGTEST_CH01_002"));
        assert_eq!(plan_a.preview_name(3), Some("CGTEST_CH02_001"));
        let item0 = plan_a.catalog.item(0).expect("item 0");
        assert_eq!(item0.members, vec![100]);
        assert_eq!(item0.keys, vec![0]);
        let item1 = plan_a.catalog.item(1).expect("group item");
        assert_eq!(item1.group_ref, Some(1));
        assert_eq!(item1.members, vec![101, 105]);
        assert_eq!(item1.keys, vec![1, 5]);

        let config = GlobalConfig::with_frame(640, 360);
        let metrics_a = plan_a.grid_metrics(&config);
        assert_eq!(metrics_a.columns, 8);
        assert_eq!(metrics_a.rows, 6);
        assert_eq!(metrics_a.header_height, 20);
        assert!(plan_a.diagnostics.scroll_marks > 0);

        // Different table data and chrome size produce a different layout.
        let table_b = cg_table(
            vec![ParamPage {
                entries: vec![200, 202],
                aux: vec![0, 0],
            }],
            Vec::new(),
            vec![ParamDomain {
                id_start: 200,
                tag: 0,
                slots: vec![9, 0xFFFF, 11],
            }],
        );
        let mut entries_b = vec![
            (
                "CGTEST_CH01_001".to_string(),
                solid(96, 48, [20, 60, 20, 255]),
            ),
            (
                "CGTEST_CH01_002".to_string(),
                solid(96, 48, [20, 60, 60, 255]),
            ),
            ("extra_bg".to_string(), solid(640, 360, [4, 4, 8, 255])),
            ("extra_closed".to_string(), solid(160, 100, [60, 20, 20, 255])),
        ];
        entries_b.sort_by(|left, right| left.0.cmp(&right.0));
        let plan_b = fixture_plan(
            "data-b",
            &table_b,
            &owned(&entries_b),
            &["cgtest_ch%02d_%03d"],
            (640, 360),
        );
        assert_eq!(plan_b.diagnostics.pages, 1);
        assert_eq!(plan_b.diagnostics.items, 2);
        assert_eq!(plan_b.diagnostics.collection, 2);
        assert_eq!(plan_b.catalog.item(0).expect("b item").keys, vec![9]);
        assert_eq!(plan_b.catalog.item(1).expect("b item").keys, vec![11]);
        let metrics_b = plan_b.grid_metrics(&config);
        assert_eq!(metrics_b.columns, 4);
        assert_eq!(metrics_b.rows, 3);
        let summary_a = plan_a.summary(&config);
        let summary_b = plan_b.summary(&config);
        assert_eq!(summary_a, plan_a.summary(&config));
        assert_ne!(summary_a, summary_b);
        assert!(summary_a.contains("pages=2 items=5"));
        assert!(summary_b.contains("pages=1 items=2"));

        // Unlock state follows the mapped collection keys, not raw ids.
        let mut store = SystemDataStore::default();
        assert!(!plan_a.catalog.global_unlocked(0, &store));
        let mut state = GalleryState::new();
        assert_eq!(
            state.handle_key("Enter", &plan_a, &config, &store),
            GalleryOutcome::Locked { item: 0 }
        );
        assert_eq!(state.mode, GalleryMode::List);
        assert_eq!(state.locked_attempts, 1);
        assert!(store.unlock_gallery(99));
        assert!(!plan_a.catalog.global_unlocked(0, &store));
        assert_eq!(plan_a.catalog.unlock_entry(0, &mut store), 1);
        assert!(plan_a.catalog.global_unlocked(0, &store));
        assert!(!plan_a.catalog.global_unlocked(1, &store));
        assert_eq!(plan_a.catalog.unlock_entry(1, &mut store), 2);
        assert!(plan_a.catalog.global_unlocked(1, &store));
        assert_eq!(plan_a.catalog.unlocked_count(&store), 2);
        assert_eq!(
            state.handle_action(GalleryAction::Right, &plan_a, &config, &store),
            GalleryOutcome::Moved
        );
        assert_eq!(
            state.handle_key("Enter", &plan_a, &config, &store),
            GalleryOutcome::OpenedView { item: 1 }
        );
        assert_eq!(state.mode, GalleryMode::View);
        assert_eq!(state.view_member, 0);
        assert_eq!(
            state.handle_key("ArrowRight", &plan_a, &config, &store),
            GalleryOutcome::ViewMemberChanged
        );
        assert_eq!(state.view_member, 1);
        assert_eq!(
            state.handle_action(GalleryAction::Down, &plan_a, &config, &store),
            GalleryOutcome::ViewItemChanged { item: 0 }
        );
        assert_eq!(
            state.handle_key("Escape", &plan_a, &config, &store),
            GalleryOutcome::ClosedView
        );
        assert_eq!(
            state.handle_key("Escape", &plan_a, &config, &store),
            GalleryOutcome::Closed
        );

        // Locked and unlocked cells render differently, and pointer hits use
        // the same data-driven layout.
        let empty = SystemDataStore::default();
        let layout_locked = plan_a.layout(&config, &GalleryState::new(), &empty);
        let mut previews = BTreeMap::new();
        for (global, (name, bytes)) in preview_a.iter().enumerate() {
            let image = crate::cz::decode(bytes).expect("preview decodes");
            let _ = name;
            previews.insert(global, Arc::new(image));
        }
        let visuals = GalleryVisuals {
            previews,
            full: None,
        };
        let mut locked_canvas = Canvas {
            width: 640,
            height: 360,
            pixels: vec![0; 640 * 360 * 4],
        };
        plan_a.draw(
            &mut locked_canvas,
            &layout_locked,
            &GalleryState::new(),
            &visuals,
            None,
        );
        let layout_unlocked = plan_a.layout(&config, &GalleryState::new(), &store);
        let mut unlocked_canvas = Canvas {
            width: 640,
            height: 360,
            pixels: vec![0; 640 * 360 * 4],
        };
        plan_a.draw(
            &mut unlocked_canvas,
            &layout_unlocked,
            &GalleryState::new(),
            &visuals,
            None,
        );
        assert_ne!(frame_hash(&locked_canvas), frame_hash(&unlocked_canvas));
        assert!(!layout_locked.cells[0].unlocked);
        assert!(layout_unlocked.cells[0].unlocked);
        let mut pointer = GalleryState::new();
        let tab = layout_unlocked.page_tabs.get(1).copied().expect("second tab");
        assert_eq!(
            pointer.handle_pointer(
                u32::try_from(tab.x + 1).unwrap_or(0),
                u32::try_from(tab.y + 1).unwrap_or(0),
                &layout_unlocked,
                &plan_a,
                &config,
                &store
            ),
            GalleryOutcome::PageChanged
        );
        assert_eq!(pointer.page, 1);

        // Malformed group references are counted rather than panicking.
        let bad = cg_table(
            vec![ParamPage {
                entries: vec![0xFFFE],
                aux: vec![0],
            }],
            Vec::new(),
            Vec::new(),
        );
        let catalog = GalleryCatalog::from_cg_table(&bad);
        assert_eq!(catalog.issues, 1);
        assert_eq!(catalog.item_count, 1);
        assert!(catalog.item(0).is_some_and(|item| item.members.is_empty()));
    }

    #[test]
    fn gallery_assets_follow_templates_names_and_missing_fallback() {
        let table = cg_table(
            vec![ParamPage {
                entries: vec![300, 301],
                aux: vec![0, 0],
            }],
            Vec::new(),
            vec![ParamDomain {
                id_start: 300,
                tag: 0,
                slots: vec![0, 1],
            }],
        );
        let entries = vec![
            ("CGTEST_CH01_001".to_string(), solid(48, 27, [10, 20, 30, 255])),
            ("CGTEST_CH01_002".to_string(), solid(48, 27, [30, 20, 10, 255])),
            ("extra_cursor".to_string(), solid(52, 31, [200, 200, 200, 255])),
        ];
        let plan = fixture_plan(
            "templates",
            &table,
            &owned(&entries),
            &["cgtest_ch%02d_%03d"],
            (320, 180),
        );
        assert_eq!(plan.diagnostics.previews, 2);
        assert_eq!(plan.diagnostics.preview_missing, 0);
        assert!(plan.diagnostics.cursor);
        assert!(!plan.diagnostics.closed);
        assert!(!plan.diagnostics.background);
        assert!(plan.diagnostics.fallback);
        assert!(!plan.diagnostics.missing);
        assert_eq!(plan.preview_name(0), Some("CGTEST_CH01_001"));
        assert_eq!(plan.preview_name(1), Some("CGTEST_CH01_002"));

        // A missing table and assets fall back safely and still respond to
        // cancel without panicking.
        let empty_table = CgTable {
            header: [0, 0, 0, 0, 0],
            pages: Vec::new(),
            groups: Vec::new(),
            domains: Vec::new(),
        };
        let empty = fixture_plan("empty", &empty_table, &[], &[], (320, 180));
        assert!(empty.diagnostics.missing);
        assert!(empty.diagnostics.fallback);
        assert_eq!(empty.diagnostics.source, "gallery");
        assert!(empty.preview_name(0).is_none());
        let config = GlobalConfig::with_frame(320, 180);
        let store = SystemDataStore::default();
        let mut state = GalleryState::new();
        assert_eq!(
            state.handle_key("Enter", &empty, &config, &store),
            GalleryOutcome::Unchanged
        );
        assert_eq!(
            state.handle_key("Escape", &empty, &config, &store),
            GalleryOutcome::Closed
        );
        let layout = empty.layout(&config, &state, &store);
        let mut canvas = Canvas {
            width: 320,
            height: 180,
            pixels: vec![0; 320 * 180 * 4],
        };
        empty.draw(&mut canvas, &layout, &state, &GalleryVisuals::default(), None);
    }

    #[test]
    fn gallery_input_sequence_is_deterministic() {
        let entries: Vec<u16> = (0..14u16).map(|index| 400 + index).collect();
        let slots: Vec<u16> = (0..14u16).collect();
        let table = cg_table(
            vec![ParamPage {
                entries: entries.clone(),
                aux: vec![0; entries.len()],
            }],
            Vec::new(),
            vec![ParamDomain {
                id_start: 400,
                tag: 0,
                slots,
            }],
        );
        let previews = preview_entries(&[14], 48, 27);
        let mut all_entries = previews.clone();
        all_entries.push(("extra_closed".to_string(), solid(160, 100, [70, 30, 30, 255])));
        let plan = fixture_plan(
            "determinism",
            &table,
            &owned(&all_entries),
            &["cgtest_ch%02d_%03d"],
            (640, 360),
        );
        assert_eq!(plan.diagnostics.items, 14);
        assert_eq!(plan.diagnostics.previews, 14);
        let config = GlobalConfig::with_frame(640, 360);
        let metrics = plan.grid_metrics(&config);
        assert_eq!(metrics.columns, 4);
        assert_eq!(metrics.rows, 3);
        let mut store = SystemDataStore::default();
        for index in 0..14usize {
            plan.catalog.unlock_entry(index, &mut store);
        }
        let keys = [
            "ArrowRight",
            "ArrowDown",
            "ArrowDown",
            "ArrowDown",
            "WheelUp",
            "WheelDown",
            "Enter",
            "Equal",
            "Equal",
            "Minus",
            "Digit0",
            "ArrowRight",
            "ArrowUp",
            "Escape",
            "ArrowRight",
            "Escape",
        ];
        let run = || -> Vec<(GalleryOutcome, GalleryState)> {
            let mut state = GalleryState::new();
            let mut trace = Vec::new();
            for key in keys {
                let outcome = if key == "WheelUp" {
                    state.handle_action(GalleryAction::WheelUp, &plan, &config, &store)
                } else if key == "WheelDown" {
                    state.handle_action(GalleryAction::WheelDown, &plan, &config, &store)
                } else {
                    state.handle_key(key, &plan, &config, &store)
                };
                trace.push((outcome, state.clone()));
            }
            trace
        };
        let first = run();
        let second = run();
        assert_eq!(first, second);
        assert_eq!(first[0].0, GalleryOutcome::Moved);
        assert_eq!(first[1].1.focus, 5);
        assert_eq!(first[2].1.focus, 9);
        assert_eq!(first[3].1.focus, 13);
        assert_eq!(first[3].1.scroll_row, 1);
        assert_eq!(first[4].0, GalleryOutcome::Scrolled);
        assert_eq!(first[4].1.scroll_row, 0);
        assert_eq!(first[5].0, GalleryOutcome::Scrolled);
        assert_eq!(first[5].1.scroll_row, 1);
        assert_eq!(first[6].0, GalleryOutcome::OpenedView { item: 13 });
        assert_eq!(first[7].1.zoom, 150);
        assert_eq!(first[8].1.zoom, 200);
        assert_eq!(first[9].1.zoom, 150);
        assert_eq!(first[10].1.zoom, 100);
        assert_eq!(first[11].0, GalleryOutcome::ViewItemChanged { item: 0 });
        assert_eq!(first[12].0, GalleryOutcome::ViewItemChanged { item: 13 });
        assert_eq!(first[13].0, GalleryOutcome::ClosedView);
        assert_eq!(first[14].0, GalleryOutcome::Unchanged);
        assert_eq!(first[15].0, GalleryOutcome::Closed);

        let mut locked_store = SystemDataStore::default();
        locked_store.unlock_gallery(9);
        let mut locked_state = GalleryState::new();
        let outcome = locked_state.handle_key("Enter", &plan, &config, &locked_store);
        assert_eq!(outcome, GalleryOutcome::Locked { item: 0 });
        assert_eq!(locked_state.mode, GalleryMode::List);
    }
}
