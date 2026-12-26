//! Read-only PE32 and PE32+ parsing.
//!
//! Only the fields the engine profile and the embedded packages need are
//! decoded: the COFF machine, the optional-header image base, the section
//! table, the resource directory, the version resource and bounded string
//! reads. Nothing here loads, maps or executes the image.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::LucaError;
use crate::exe::resources::{EMBEDDED_PAK_TYPE, ResourceEntry, ResourceId, ResourceTree};
use crate::exe::version::VersionInfo;
use crate::pak::PakHeader;
use crate::pak::Pak;

/// Largest executable accepted for parsing; a damaged file cannot force an
/// unbounded allocation.
pub const MAX_IMAGE_BYTES: usize = 512 * 1024 * 1024;
/// Upper bound on the section count.
const MAX_SECTIONS: usize = 96;
/// Data directory slot of the resource table.
const RESOURCE_DIRECTORY: usize = 2;
/// Resource type id of `RT_VERSION`.
const RT_VERSION: u32 = 16;
/// Default string scan bounds used by the probe.
pub const DEFAULT_STRING_MIN: usize = 4;
pub const DEFAULT_STRING_MAX: usize = 256;
pub const DEFAULT_STRING_BUDGET: usize = 64 * 1024 * 1024;

/// One entry of the PE section table, named and addressable in both address
/// spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_pointer: u32,
    pub raw_size: u32,
}

/// An embedded `*.PAK` image stored inside the executable's resources.
#[derive(Clone, Debug)]
pub struct EmbeddedPackage {
    /// The resource leaf holding the package bytes.
    pub entry: ResourceEntry,
    /// Package header parsed from the first 36 bytes of the resource.
    pub header: PakHeader,
    /// The `flags & 7` words that follow the header, when their count is
    /// recorded.
    pub pre: Option<Vec<u32>>,
}

impl EmbeddedPackage {
    /// Package bytes inside the image.
    pub fn bytes<'a>(&self, image: &'a ExeImage) -> Result<&'a [u8], LucaError> {
        image.resource_bytes(&self.entry)
    }

    /// Open the embedded resource with the regular package reader.
    pub fn open<'a>(&self, image: &'a ExeImage) -> Result<Pak<std::io::Cursor<&'a [u8]>>, LucaError> {
        let bytes = self.bytes(image)?;
        Pak::from_reader(std::io::Cursor::new(bytes), bytes.len() as u64)
    }
}

/// A parsed executable image held in memory for bounded, read-only queries.
pub struct ExeImage {
    bytes: Vec<u8>,
    machine: u16,
    pe32_plus: bool,
    image_base: u64,
    size_of_headers: u32,
    sections: Vec<Section>,
    resources: ResourceTree,
}

impl std::fmt::Debug for ExeImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExeImage")
            .field("machine", &self.machine)
            .field("pe32_plus", &self.pe32_plus)
            .field("image_base", &self.image_base)
            .field("sections", &self.sections.len())
            .field("resources", &self.resources.entries.len())
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

impl ExeImage {
    /// Read and parse an executable from disk.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LucaError> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let len = usize::try_from(len)
            .map_err(|_| LucaError::Invalid("executable length does not fit in memory".to_string()))?;
        if len > MAX_IMAGE_BYTES {
            return Err(LucaError::Invalid(format!(
                "executable is {len} bytes, above the {MAX_IMAGE_BYTES}-byte limit"
            )));
        }
        let mut bytes = Vec::with_capacity(len);
        file.read_to_end(&mut bytes)?;
        Self::parse(bytes)
    }

    /// Parse an executable already in memory.
    pub fn parse(bytes: Vec<u8>) -> Result<Self, LucaError> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(LucaError::Invalid(format!(
                "executable is {} bytes, above the {MAX_IMAGE_BYTES}-byte limit",
                bytes.len()
            )));
        }
        let headers = parse_headers(&bytes)?;
        let resources = match headers.resource_directory {
            Some((rva, size)) if rva != 0 || size != 0 => ResourceTree::parse(
                &bytes,
                rva,
                size,
                |address| resolve_rva(&headers, &bytes, address),
            )?,
            _ => ResourceTree::default(),
        };
        Ok(Self {
            bytes,
            machine: headers.machine,
            pe32_plus: headers.pe32_plus,
            image_base: headers.image_base,
            size_of_headers: headers.size_of_headers,
            sections: headers.sections,
            resources,
        })
    }

    pub fn machine(&self) -> u16 {
        self.machine
    }

    pub fn is_pe32_plus(&self) -> bool {
        self.pe32_plus
    }

    pub fn image_base(&self) -> u64 {
        self.image_base
    }

    /// Raw image bytes, for bounded reads of static tables referenced by
    /// section offsets.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|section| section.name == name)
    }

    /// Translate a relative virtual address into a file offset.
    ///
    /// Addresses below the size of headers map one to one; addresses inside a
    /// section map through its raw pointer and must fall within its raw size,
    /// so uninitialised tail bytes are not mistaken for file data.
    pub fn rva_to_offset(&self, rva: u32) -> Option<usize> {
        if rva < self.size_of_headers && (rva as usize) < self.bytes.len() {
            return Some(rva as usize);
        }
        resolve_in_sections(&self.sections, &self.bytes, rva)
    }

    /// Restrict a read to initialized bytes of the selected section. Checking
    /// the first RVA alone can accidentally read the next on-disk section.
    pub(crate) fn section_bytes(&self, name: &str, rva: u32, len: usize) -> Option<&[u8]> {
        let section = self.section(name)?;
        let offset = rva.checked_sub(section.virtual_address)?;
        let end = offset.checked_add(u32::try_from(len).ok()?)?;
        if end > section.virtual_size.min(section.raw_size) {
            return None;
        }
        let start = self.rva_to_offset(rva)?;
        self.bytes.get(start..start.checked_add(len)?)
    }

    pub fn resources(&self) -> &ResourceTree {
        &self.resources
    }

    /// Borrow the bytes declared by one resource leaf.
    pub fn resource_bytes(&self, entry: &ResourceEntry) -> Result<&[u8], LucaError> {
        let end = entry
            .offset
            .checked_add(entry.size)
            .ok_or_else(|| LucaError::Invalid("resource range overflows".to_string()))?;
        self.bytes.get(entry.offset..end).ok_or_else(|| {
            LucaError::Invalid(format!(
                "resource at {:#x} of {} bytes passes the image end",
                entry.offset, entry.size
            ))
        })
    }

    /// Every resource stored under the engine's embedded-package type, its
    /// header parsed with the regular package header reader.
    pub fn embedded_packages(&self) -> Result<Vec<EmbeddedPackage>, LucaError> {
        let mut packages = Vec::new();
        for entry in self.resources.entries() {
            let ResourceId::Name(kind) = &entry.kind else {
                continue;
            };
            if !kind.eq_ignore_ascii_case(EMBEDDED_PAK_TYPE) {
                continue;
            }
            let bytes = self.resource_bytes(entry)?;
            let header = PakHeader::parse(bytes)?;
            let pre = match header.pre_count() {
                Some(count) => {
                    let end = 36usize
                        .checked_add(count as usize * 4)
                        .ok_or_else(|| LucaError::Invalid("pre-data size overflows".to_string()))?;
                    let raw = bytes.get(36..end).ok_or_else(|| {
                        LucaError::Invalid(format!(
                            "embedded package at {:#x} is too short for {count} pre-data words",
                            entry.offset
                        ))
                    })?;
                    let mut words = Vec::with_capacity(count as usize);
                    for word in raw.as_chunks::<4>().0 {
                        words.push(u32::from_le_bytes(*word));
                    }
                    Some(words)
                }
                None => None,
            };
            packages.push(EmbeddedPackage {
                entry: entry.clone(),
                header,
                pre,
            });
        }
        Ok(packages)
    }

    /// Version resource of the image, when it carries one.
    pub fn version_info(&self) -> Result<Option<VersionInfo>, LucaError> {
        let version = ResourceId::Id(RT_VERSION);
        let Some(entry) = self.resources.by_kind(&version).next() else {
            return Ok(None);
        };
        let bytes = self.resource_bytes(entry)?;
        Ok(Some(VersionInfo::parse(bytes)?))
    }

    /// Read a NUL-terminated printable ASCII string at a relative virtual
    /// address. Anything non-printable or longer than `max_len` characters is
    /// rejected; the terminating NUL is not counted against the bound.
    pub fn ascii_c_string(&self, rva: u32, max_len: usize) -> Option<&str> {
        let offset = self.rva_to_offset(rva)?;
        let limit = offset
            .saturating_add(max_len)
            .saturating_add(1)
            .min(self.bytes.len());
        let tail = self.bytes.get(offset..limit)?;
        let end = tail.iter().position(|&byte| byte == 0)?;
        let raw = tail.get(..end)?;
        if raw.is_empty() || !raw.iter().all(|&byte| (0x20..=0x7e).contains(&byte)) {
            return None;
        }
        std::str::from_utf8(raw).ok()
    }

    /// Scan NUL-terminated printable ASCII runs of the named sections (or of
    /// every section when `sections` is `None`), stopping after `budget`
    /// scanned bytes. Results keep first-seen order without duplicates.
    pub fn ascii_strings(
        &self,
        sections: Option<&[&str]>,
        min_len: usize,
        max_len: usize,
        budget: usize,
    ) -> Vec<String> {
        if min_len == 0 || max_len < min_len {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        let mut spent = 0usize;
        for section in &self.sections {
            if spent >= budget {
                break;
            }
            if let Some(names) = sections
                && !names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&section.name))
            {
                continue;
            }
            let start = section.raw_pointer as usize;
            let end = start
                .saturating_add(section.raw_size as usize)
                .min(self.bytes.len());
            let stop = end.min(start.saturating_add(budget - spent));
            if stop <= start {
                continue;
            }
            let slice = &self.bytes[start..stop];
            spent += slice.len();
            scan_ascii(slice, min_len, max_len, &mut seen, &mut found);
        }
        found
    }
}

fn scan_ascii(
    slice: &[u8],
    min_len: usize,
    max_len: usize,
    seen: &mut HashSet<String>,
    found: &mut Vec<String>,
) {
    let mut at = 0usize;
    while at < slice.len() {
        while at < slice.len() && !(0x20..=0x7e).contains(&slice[at]) {
            at += 1;
        }
        if at >= slice.len() {
            break;
        }
        let start = at;
        while at < slice.len() && (0x20..=0x7e).contains(&slice[at]) {
            at += 1;
        }
        let len = at - start;
        let terminated = at < slice.len() && slice[at] == 0;
        if terminated && len >= min_len && len <= max_len {
            let text = &slice[start..at];
            // Every byte was checked to be printable ASCII.
            if let Ok(text) = std::str::from_utf8(text)
                && seen.insert(text.to_owned())
            {
                found.push(text.to_owned());
            }
        }
        if at < slice.len() {
            at += 1;
        }
    }
}

struct Headers {
    machine: u16,
    pe32_plus: bool,
    image_base: u64,
    size_of_headers: u32,
    sections: Vec<Section>,
    resource_directory: Option<(u32, u32)>,
}

fn parse_headers(bytes: &[u8]) -> Result<Headers, LucaError> {
    if bytes.len() < 0x40 {
        return Err(LucaError::Invalid(format!(
            "image is {} bytes, shorter than a DOS header",
            bytes.len()
        )));
    }
    if bytes[0..2] != *b"MZ" {
        return Err(LucaError::Invalid("image does not start with MZ".to_string()));
    }
    let pe_offset = read_u32(bytes, 0x3c)? as usize;
    let signature = bytes.get(pe_offset..pe_offset + 4).ok_or_else(|| {
        LucaError::Invalid(format!("PE header offset {pe_offset:#x} is past the image"))
    })?;
    if signature != b"PE\0\0" {
        return Err(LucaError::Invalid(format!(
            "no PE signature at {pe_offset:#x}"
        )));
    }
    let machine = read_u16(bytes, pe_offset + 4)?;
    let section_count = read_u16(bytes, pe_offset + 6)? as usize;
    if section_count > MAX_SECTIONS {
        return Err(LucaError::Invalid(format!(
            "image declares {section_count} sections, above {MAX_SECTIONS}"
        )));
    }
    let optional_size = read_u16(bytes, pe_offset + 20)? as usize;
    let optional = pe_offset + 24;
    let optional_end = optional.checked_add(optional_size).ok_or_else(|| {
        LucaError::Invalid("optional header size overflows".to_string())
    })?;
    if optional_end > bytes.len() {
        return Err(LucaError::Invalid(
            "optional header passes the image end".to_string(),
        ));
    }
    let magic = read_u16(bytes, optional)?;
    let (pe32_plus, data_directory_base, image_base) = match magic {
        0x010b => (false, optional + 96, u64::from(read_u32(bytes, optional + 28)?)),
        0x020b => (
            true,
            optional + 112,
            read_u64(bytes, optional + 24)?,
        ),
        other => {
            return Err(LucaError::Invalid(format!(
                "optional header magic {other:#06x} is not PE32 or PE32+"
            )));
        }
    };
    if data_directory_base + 16 > optional_end {
        return Err(LucaError::Invalid(
            "optional header is too short for data directories".to_string(),
        ));
    }
    let directory_count = read_u32(
        bytes,
        if pe32_plus {
            optional + 108
        } else {
            optional + 92
        },
    )? as usize;
    let size_of_headers = read_u32(bytes, optional + 60)?;
    let resource_directory = if directory_count > RESOURCE_DIRECTORY {
        let at = data_directory_base + RESOURCE_DIRECTORY * 8;
        if at + 8 > optional_end {
            return Err(LucaError::Invalid(
                "resource data directory is outside the optional header".to_string(),
            ));
        }
        let rva = read_u32(bytes, at)?;
        let size = read_u32(bytes, at + 4)?;
        Some((rva, size))
    } else {
        None
    };

    let table = optional_end;
    let table_end = table
        .checked_add(section_count * 40)
        .ok_or_else(|| LucaError::Invalid("section table size overflows".to_string()))?;
    if table_end > bytes.len() {
        return Err(LucaError::Invalid(
            "section table passes the image end".to_string(),
        ));
    }
    let mut sections = Vec::with_capacity(section_count);
    for index in 0..section_count {
        let at = table + index * 40;
        let name_raw = &bytes[at..at + 8];
        let end = name_raw.iter().position(|&byte| byte == 0).unwrap_or(8);
        let name = String::from_utf8_lossy(&name_raw[..end]).into_owned();
        sections.push(Section {
            name,
            virtual_size: read_u32(bytes, at + 8)?,
            virtual_address: read_u32(bytes, at + 12)?,
            raw_size: read_u32(bytes, at + 16)?,
            raw_pointer: read_u32(bytes, at + 20)?,
        });
    }
    Ok(Headers {
        machine,
        pe32_plus,
        image_base,
        size_of_headers,
        sections,
        resource_directory,
    })
}

fn resolve_rva(headers: &Headers, bytes: &[u8], rva: u32) -> Option<usize> {
    if rva < headers.size_of_headers && (rva as usize) < bytes.len() {
        return Some(rva as usize);
    }
    resolve_in_sections(&headers.sections, bytes, rva)
}

fn resolve_in_sections(sections: &[Section], bytes: &[u8], rva: u32) -> Option<usize> {
    for section in sections {
        let Some(delta) = rva.checked_sub(section.virtual_address) else {
            continue;
        };
        if delta < section.raw_size {
            let offset = (section.raw_pointer as u64).checked_add(u64::from(delta))?;
            let offset = usize::try_from(offset).ok()?;
            return (offset < bytes.len()).then_some(offset);
        }
    }
    None
}

fn read_u16(bytes: &[u8], at: usize) -> Result<u16, LucaError> {
    let raw = bytes
        .get(at..at + 2)
        .ok_or_else(|| LucaError::Invalid(format!("u16 at {at:#x} is missing")))?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, LucaError> {
    let raw = bytes
        .get(at..at + 4)
        .ok_or_else(|| LucaError::Invalid(format!("u32 at {at:#x} is missing")))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn read_u64(bytes: &[u8], at: usize) -> Result<u64, LucaError> {
    let raw = bytes
        .get(at..at + 8)
        .ok_or_else(|| LucaError::Invalid(format!("u64 at {at:#x} is missing")))?;
    Ok(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}
