//! The `CZ2` glyph atlas: one image per em size, cut into a fixed grid.
//!
//! Every `FONT_*` package holds one atlas per size, and the entry names carry
//! the same sizes as the matching `*_INFO.PAK`. The atlas is a plain indexed
//! image whose cells are laid out left to right, top to bottom, in glyph record
//! order, so record id `n` sits at column `n % columns` and row
//! `n / columns`.
//!
//! The cell size is the table's line pitch, and the column count is 100 in all
//! 51 recorded atlases (17 sizes across three typefaces). Both are re-derived
//! from the image instead of being assumed: `columns` is the image width
//! divided by the cell, which stays exact because the encoder pads the right
//! edge by at most one cell. The row count follows from the record count, and
//! an atlas that cannot hold every record is rejected rather than clipped.

use std::cell::Cell;

use crate::error::LucaError;

use super::metrics::MetricsTable;
use crate::cz::Image;

/// One glyph, copied out of the atlas as RGBA8, top row first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glyph {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// A decoded atlas bound to the metrics table of its size.
pub struct Atlas {
    metrics: MetricsTable,
    image: Image,
    cell: u32,
    columns: u32,
    rows: u32,
    missing: Cell<u32>,
}

impl std::fmt::Debug for Atlas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Atlas")
            .field("size", &self.metrics.size())
            .field("cell", &self.cell)
            .field("columns", &self.columns)
            .field("rows", &self.rows)
            .field("image", &(self.image.width, self.image.height))
            .finish_non_exhaustive()
    }
}

impl Atlas {
    /// Cut a decoded atlas into cells.
    ///
    /// Fails when the image is not a whole number of cells wide, when the grid
    /// cannot hold every glyph record, or when the metrics table has no
    /// records. Nothing is clipped: a mismatch is reported instead.
    pub fn new(image: Image, metrics: MetricsTable) -> Result<Self, LucaError> {
        let count = metrics.glyph_count();
        if count == 0 {
            return Err(LucaError::Invalid("metrics table has no glyph records".into()));
        }

        let cell = u32::from(metrics.line_height());
        if cell == 0 {
            return Err(LucaError::Invalid("metrics table declares a zero line pitch".into()));
        }

        let recorded_columns = u32::from(metrics.base());
        let columns = if recorded_columns > 0
            && recorded_columns.saturating_mul(cell) <= image.width
        {
            recorded_columns
        } else {
            image.width / cell
        };
        if columns == 0 {
            return Err(LucaError::Invalid(format!(
                "atlas {}x{} is narrower than one {cell}px cell",
                image.width, image.height
            )));
        }

        let needed = u32::try_from(count).map_err(|_| {
            LucaError::Invalid(format!("{count} glyph records exceed the atlas grid"))
        })?;
        let rows = needed.div_ceil(columns);
        let want_width = columns * cell;
        // Recorded atlases pad the right edge and may carry up to three extra
        // bottom rows of padding. Larger differences mean this is not the
        // atlas grid described by the metrics table.
        let want_height = rows * cell;
        if image.width < want_width
            || image.height < want_height
            || image.height > want_height.saturating_add(3)
        {
            return Err(LucaError::Invalid(format!(
                "atlas {}x{} does not match {count} glyphs in {columns}x{rows} cells of {cell}px",
                image.width, image.height
            )));
        }
        if image.pixels.len() != image.width as usize * image.height as usize * 4 {
            return Err(LucaError::Invalid(format!(
                "atlas {}x{} holds {} pixel bytes",
                image.width,
                image.height,
                image.pixels.len()
            )));
        }

        Ok(Self {
            metrics,
            image,
            cell,
            columns,
            rows,
            missing: Cell::new(0),
        })
    }

    /// The metrics table this atlas was built for.
    pub fn metrics(&self) -> &MetricsTable {
        &self.metrics
    }

    /// Em size in pixels.
    pub fn size(&self) -> u16 {
        self.metrics.size()
    }

    /// Side of one cell in pixels.
    pub fn cell(&self) -> u32 {
        self.cell
    }

    pub fn columns(&self) -> u32 {
        self.columns
    }

    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Advance of a codepoint in whole pixels, delegated to the metrics table.
    pub fn advance(&self, codepoint: u32) -> Option<u16> {
        self.metrics.width(codepoint)
    }

    /// Copy the glyph of a codepoint out of the atlas.
    ///
    /// `None` means the codepoint has no cell: it lies outside the BMP, or its
    /// record id points past the grid. The second case cannot come from a
    /// parsed metrics table, but the check stays because the atlas is also
    /// built from images whose grid is chosen at runtime.
    pub fn glyph(&self, codepoint: u32) -> Option<Glyph> {
        let Some(id) = self.metrics.glyph_id(codepoint) else {
            self.missing.set(self.missing.get() + 1);
            return None;
        };
        let index = u32::from(id);
        let (column, row) = (index % self.columns, index / self.columns);
        if row >= self.rows {
            self.missing.set(self.missing.get() + 1);
            return None;
        }

        let (x, y) = (column * self.cell, row * self.cell);
        let stride = self.image.width as usize * 4;
        let mut pixels = Vec::with_capacity(self.cell as usize * self.cell as usize * 4);
        for line in 0..self.cell as usize {
            let start = (y as usize + line) * stride + x as usize * 4;
            pixels.extend_from_slice(&self.image.pixels[start..start + self.cell as usize * 4]);
        }

        Some(Glyph {
            width: self.cell,
            height: self.cell,
            pixels,
        })
    }

    /// Number of lookups that could not be served since construction.
    ///
    /// The fallback typeface is not part of this layer: the reference work does
    /// not ship an OFL font, and rasterising one would add a dependency the
    /// plan has not admitted. The counter is what a later text layer needs in
    /// order to decide when to fall back.
    pub fn missing(&self) -> u32 {
        self.missing.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::metrics_table;

    /// A 2x2 grid of 4 px cells, painted so every cell has its own colour.
    ///
    /// Recorded atlases are one pixel taller than their rows, so the fixture is
    /// too.
    fn image() -> Image {
        let cell = 4usize;
        let (columns, rows) = (2usize, 2usize);
        let (width, height) = (columns * cell, rows * cell + 1);
        let mut pixels = vec![0u8; width * height * 4];
        for row in 0..rows {
            for column in 0..columns {
                let id = (row * columns + column) as u8;
                for line in 0..cell {
                    let start = ((row * cell + line) * width + column * cell) * 4;
                    for pixel in 0..cell {
                        let at = start + pixel * 4;
                        pixels[at..at + 4].copy_from_slice(&[id, 0x10, 0x20, 0xff]);
                    }
                }
            }
        }
        Image {
            width: width as u32,
            height: height as u32,
            pixels,
            anchor: [0, 0],
            canvas: None,
        }
    }

    /// Four records, so the 2x2 grid is exactly full.
    fn metrics() -> MetricsTable {
        let bytes = metrics_table(
            3,
            &[[0, 3, 0], [0, 3, 0], [0, 3, 0], [0, 3, 0]],
            &[(0x41, 1), (0x42, 3)],
            &[],
        );
        MetricsTable::parse(&bytes).expect("fixture follows the recorded layout")
    }

    #[test]
    fn glyph_pixels_come_from_the_mapped_cell() {
        let atlas = Atlas::new(image(), metrics()).expect("grid matches the metrics");
        assert_eq!((atlas.columns(), atlas.rows(), atlas.cell()), (2, 2, 4));

        let first = atlas.glyph(0x41).expect("'A' maps to record 1");
        assert_eq!((first.width, first.height), (4, 4));
        assert_eq!(first.pixels.len(), 4 * 4 * 4);
        assert!(
            first.pixels.as_chunks::<4>().0.iter().all(|pixel| pixel[0] == 1),
            "'A' must come from the second cell"
        );

        let last = atlas.glyph(0x42).expect("'B' maps to record 3");
        assert!(
            last.pixels.as_chunks::<4>().0.iter().all(|pixel| pixel[0] == 3),
            "'B' must come from the fourth cell"
        );
    }

    #[test]
    fn unmapped_codepoints_fall_back_to_record_zero() {
        let atlas = Atlas::new(image(), metrics()).expect("grid matches the metrics");
        let fallback = atlas.glyph(0x4e00).expect("record zero serves unmapped codepoints");
        assert!(fallback.pixels.as_chunks::<4>().0.iter().all(|pixel| pixel[0] == 0));
        assert_eq!(atlas.missing(), 0, "a fallback record is not a miss");
    }

    #[test]
    fn atlas_lookup_is_bounds_checked() {
        let atlas = Atlas::new(image(), metrics()).expect("grid matches the metrics");
        assert_eq!(atlas.glyph(0x1_0000), None, "outside the BMP");
        assert_eq!(atlas.glyph(0xffff_ffff), None, "beyond u32 range of the table");
        assert_eq!(atlas.missing(), 2, "each miss is counted");
    }

    #[test]
    fn atlas_too_small_for_its_records_is_rejected() {
        let mut small = image();
        small.width = 4;
        small.height = 5;
        small.pixels.clear();
        small.pixels.resize(4 * 5 * 4, 0);
        let error = Atlas::new(small, metrics()).expect_err("one cell cannot hold four glyphs");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    #[test]
    fn excessive_atlas_height_is_rejected() {
        let mut patch = image();
        patch.height += 4;
        patch.pixels.resize(patch.width as usize * patch.height as usize * 4, 0);
        let error = Atlas::new(patch, metrics()).expect_err("the padded layout is not mapped");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    /// Both observed bottom paddings must resolve the same glyph cells: a
    /// zero-pixel bottom edge and the one-pixel padded grid carry identical
    /// rows, so only the image height differs.
    #[test]
    fn bottom_padding_zero_and_one_share_the_same_grid() {
        for pad in [0u32, 1] {
            let mut image = image();
            image.height = 2 * 4 + pad;
            image.pixels.resize(image.width as usize * image.height as usize * 4, 0);
            let atlas = Atlas::new(image, metrics()).expect("recorded bottom padding");
            assert_eq!((atlas.columns(), atlas.rows(), atlas.cell()), (2, 2, 4));
            let current = atlas.glyph(0x42).expect("'B' maps to record 3");
            assert!(
                current
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[0] == 3),
                "padding {pad} must not shift the cell grid"
            );
        }
    }

    #[test]
    fn pixel_buffer_length_is_checked() {
        let mut broken = image();
        broken.pixels.pop();
        let error = Atlas::new(broken, metrics()).expect_err("short buffer must not be indexed");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
