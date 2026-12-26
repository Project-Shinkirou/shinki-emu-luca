//! Asset layout for a custom destination selector. No available destinations
//! are stored here. Those come from the active script's dispatch.
use crate::error::LucaError;
use crate::exe::ExeImage;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct MapPoint {
    pub preview: u16,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub require: Vec<u16>,
    #[serde(default)]
    pub exclude: Vec<u16>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct MapModel {
    pub task: String,
    pub reference: [u16; 2],
    pub background: String,
    pub preview: String,
    pub calendar: String,
    pub digits: String,
    pub icon_table_rva: u32,
    pub icon_count: u16,
    pub preview_rows: u16,
    pub preview_position: [u16; 2],
    pub calendar_position: [u16; 2],
    pub month_position: [u16; 2],
    pub day_position: [u16; 2],
    pub locations: Vec<[u16; 2]>,
    pub points: BTreeMap<i32, MapPoint>,
    /// Search by the selector's position word. A location can change
    /// between menus without changing the result id passed to the script.
    #[serde(default)]
    pub preview_by_selector: BTreeMap<u16, BTreeMap<i32, u16>>,
    #[serde(skip)]
    pub(crate) icons: Vec<u16>,
    #[serde(skip)]
    pub(crate) focus:Option<crate::scene::motion::curves::Timeline>,
    #[serde(default)]
    pub animation:Option<u16>,
}

impl MapModel {
    pub(super) fn validate(&self) -> Result<(), LucaError> {
        let [width, height] = self.reference;
        if self.task.is_empty()
            || width == 0
            || height == 0
            || !(1..=256).contains(&self.icon_count)
            || self.preview_rows == 0
            || self.locations.len() != usize::from(self.preview_rows)
            || self
                .locations
                .iter()
                .any(|&[x, y]| x >= width || y >= height)
            || self.points.is_empty()
            || self.points.iter().any(|(&value, point)| {
                !(0..i32::from(self.icon_count)).contains(&value)
                    || point.preview >= self.preview_rows
            })
            || self.preview_by_selector.values().any(|values| {
                values
                    .iter()
                    .any(|(key, row)| !self.points.contains_key(key) || *row >= self.preview_rows)
            })
            || [
                &self.background,
                &self.preview,
                &self.calendar,
                &self.digits,
            ]
            .iter()
            .any(|s| s.is_empty())
        {
            return Err(LucaError::Invalid("invalid map selector profile".into()));
        }
        Ok(())
    }

    /// Fetch only bounded asset words from the matched executable's immutable data.
    pub(super) fn bind(&mut self, image: &ExeImage) -> Option<()> {
        self.icons = (0..u32::from(self.icon_count))
            .map(|i| {
                let rva = self.icon_table_rva.checked_add(4 * i)?;
                let start = image.rva_to_offset(rva)?;
                let end = image.rva_to_offset(rva.checked_add(3)?)?;
                if end.checked_sub(start)? != 3 {
                    return None;
                }
                let raw = image.bytes().get(start..=end)?;
                u16::try_from(u32::from_le_bytes(raw.try_into().ok()?)).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(())
    }
}
