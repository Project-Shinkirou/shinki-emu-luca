//! Resource directory tree of a PE image.
//!
//! The tree is three levels deep: type → name/id → language, with each
//! language leaf pointing at an `IMAGE_RESOURCE_DATA_ENTRY`. Both the file
//! offset and the declared size are kept so a caller can read exactly the
//! bytes of one resource without trusting offsets computed elsewhere.

use crate::error::LucaError;

/// Resource type name under which the engine stores `*.PAK` images inside its
/// executable. Comparison is case-insensitive ASCII.
pub const EMBEDDED_PAK_TYPE: &str = "PAK";

/// Upper bound on directory entries across the whole resource tree.
const MAX_ENTRIES: usize = 65_536;
/// Upper bound on the length of one resource name, in UTF-16 code units.
const MAX_NAME_CHARS: usize = 256;

/// A resource tree key: either a numeric identifier or a named string.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceId {
    Id(u32),
    Name(String),
}

impl ResourceId {
    pub fn id(&self) -> Option<u32> {
        match self {
            Self::Id(id) => Some(*id),
            Self::Name(_) => None,
        }
    }

    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            Self::Id(_) => None,
        }
    }

    /// Stable textual label used by probes and baselines: decimal for ids,
    /// the name itself for named keys.
    pub fn label(&self) -> String {
        match self {
            Self::Id(id) => id.to_string(),
            Self::Name(name) => name.clone(),
        }
    }
}

/// One resource leaf: type, name/id, language and where its bytes live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceEntry {
    pub kind: ResourceId,
    pub name: ResourceId,
    pub language: ResourceId,
    pub rva: u32,
    pub offset: usize,
    pub size: usize,
    pub code_page: u32,
}

/// Every resource leaf found in the image, in tree order.
#[derive(Clone, Debug, Default)]
pub struct ResourceTree {
    pub entries: Vec<ResourceEntry>,
}

impl ResourceTree {
    /// Walk the directory tree rooted at `directory_rva`.
    ///
    /// `directory_size` bounds the resource region relative to the directory
    /// start; zero falls back to the end of the image. `rva_to_offset`
    /// resolves the runtime addresses of the data entries.
    pub(crate) fn parse<F>(
        bytes: &[u8],
        directory_rva: u32,
        directory_size: u32,
        rva_to_offset: F,
    ) -> Result<Self, LucaError>
    where
        F: Fn(u32) -> Option<usize>,
    {
        let dir_offset = rva_to_offset(directory_rva).ok_or_else(|| {
            LucaError::Invalid(format!(
                "resource directory rva {directory_rva:#x} is outside every section"
            ))
        })?;
        if dir_offset >= bytes.len() {
            return Err(LucaError::Invalid(format!(
                "resource directory offset {dir_offset:#x} is past the image end"
            )));
        }
        let limit = if directory_size == 0 {
            bytes.len()
        } else {
            dir_offset
                .checked_add(directory_size as usize)
                .map_or(bytes.len(), |end| end.min(bytes.len()))
        };

        let mut parser = Parser {
            bytes,
            base: dir_offset,
            limit,
            rva_to_offset,
            seen: 0,
            entries: Vec::new(),
        };
        let mut path = Vec::with_capacity(3);
        parser.directory(0, 0, &mut path)?;
        Ok(Self {
            entries: parser.entries,
        })
    }

    pub fn entries(&self) -> &[ResourceEntry] {
        &self.entries
    }

    /// Every leaf of one resource type.
    pub fn by_kind<'a>(&'a self, kind: &'a ResourceId) -> impl Iterator<Item = &'a ResourceEntry> + 'a {
        self.entries.iter().filter(move |entry| &entry.kind == kind)
    }
}

struct Parser<'a, F> {
    bytes: &'a [u8],
    /// File offset of the resource directory root; inner offsets are relative
    /// to it.
    base: usize,
    limit: usize,
    rva_to_offset: F,
    seen: usize,
    entries: Vec<ResourceEntry>,
}

impl<F> Parser<'_, F>
where
    F: Fn(u32) -> Option<usize>,
{
    fn read(&self, relative: usize, len: usize) -> Result<&[u8], LucaError> {
        let start = self
            .base
            .checked_add(relative)
            .ok_or_else(|| LucaError::Invalid("resource offset overflows".to_string()))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| LucaError::Invalid("resource offset overflows".to_string()))?;
        if end > self.limit {
            return Err(LucaError::Invalid(format!(
                "resource structure at {relative:#x} needs {len} bytes but the region ends at {:#x}",
                self.limit - self.base
            )));
        }
        self.bytes
            .get(start..end)
            .ok_or_else(|| LucaError::Invalid(format!("resource bytes at {start:#x} are missing")))
    }

    fn u16_at(&self, relative: usize) -> Result<u16, LucaError> {
        let raw = self.read(relative, 2)?;
        Ok(u16::from_le_bytes([raw[0], raw[1]]))
    }

    fn u32_at(&self, relative: usize) -> Result<u32, LucaError> {
        let raw = self.read(relative, 4)?;
        Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    fn name_at(&self, relative: usize) -> Result<ResourceId, LucaError> {
        let units = self.u16_at(relative)? as usize;
        if units == 0 || units > MAX_NAME_CHARS {
            return Err(LucaError::Invalid(format!(
                "resource name length {units} is out of range"
            )));
        }
        let raw = self.read(relative + 2, units * 2)?;
        let mut wide = Vec::with_capacity(units);
        for pair in raw.as_chunks::<2>().0 {
            wide.push(u16::from_le_bytes(*pair));
        }
        let name = String::from_utf16(&wide).map_err(|_| {
            LucaError::Invalid(format!("resource name at {relative:#x} is not UTF-16"))
        })?;
        Ok(ResourceId::Name(name))
    }

    /// Walk one `IMAGE_RESOURCE_DIRECTORY`. `depth` selects the path component
    /// the entries belong to; level three entries must be data leaves.
    fn directory(
        &mut self,
        relative: usize,
        depth: usize,
        path: &mut Vec<ResourceId>,
    ) -> Result<(), LucaError> {
        let named = self.u16_at(relative + 12)? as usize;
        let ids = self.u16_at(relative + 14)? as usize;
        let count = named
            .checked_add(ids)
            .ok_or_else(|| LucaError::Invalid("resource directory entry count overflows".to_string()))?;
        self.seen = self
            .seen
            .checked_add(count)
            .ok_or_else(|| LucaError::Invalid("resource directory is too large".to_string()))?;
        if self.seen > MAX_ENTRIES {
            return Err(LucaError::Invalid(format!(
                "resource directory exceeds {MAX_ENTRIES} entries"
            )));
        }

        for index in 0..count {
            let entry_at = relative + 16 + index * 8;
            let name_field = self.u32_at(entry_at)?;
            let data_field = self.u32_at(entry_at + 4)?;
            let key = if name_field & 0x8000_0000 != 0 {
                self.name_at((name_field & 0x7fff_ffff) as usize)?
            } else {
                ResourceId::Id(name_field)
            };
            let is_directory = data_field & 0x8000_0000 != 0;
            let target = (data_field & 0x7fff_ffff) as usize;
            // Levels: 0 = type, 1 = name, 2 = language whose entries are data
            // leaves. `path` holds the type and name already walked.
            if depth == 2 {
                if is_directory {
                    return Err(LucaError::Invalid(
                        "resource directory nests below the language level".to_string(),
                    ));
                }
                let leaf = self.leaf(target, key, path)?;
                self.entries.push(leaf);
            } else {
                if !is_directory {
                    return Err(LucaError::Invalid(format!(
                        "resource data leaf appears at directory depth {depth}"
                    )));
                }
                path.push(key);
                self.directory(target, depth + 1, path)?;
                path.pop();
            }
        }
        Ok(())
    }

    fn leaf(
        &self,
        relative: usize,
        language: ResourceId,
        path: &[ResourceId],
    ) -> Result<ResourceEntry, LucaError> {
        let (kind, name) = match path {
            [kind, name] => (kind.clone(), name.clone()),
            _ => {
                return Err(LucaError::Invalid(format!(
                    "resource leaf has {} path levels instead of two",
                    path.len()
                )));
            }
        };
        let rva = self.u32_at(relative)?;
        let size = self.u32_at(relative + 4)? as usize;
        let code_page = self.u32_at(relative + 8)?;
        let offset = (self.rva_to_offset)(rva).ok_or_else(|| {
            LucaError::Invalid(format!(
                "resource data rva {rva:#x} is outside every section"
            ))
        })?;
        let end = offset
            .checked_add(size)
            .ok_or_else(|| LucaError::Invalid("resource data range overflows".to_string()))?;
        if end > self.bytes.len() {
            return Err(LucaError::Invalid(format!(
                "resource data at {offset:#x} of {size} bytes passes the image end"
            )));
        }
        Ok(ResourceEntry {
            kind,
            name,
            language,
            rva,
            offset,
            size,
            code_page,
        })
    }
}
