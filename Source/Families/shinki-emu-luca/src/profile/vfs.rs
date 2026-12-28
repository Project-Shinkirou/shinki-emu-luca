use super::{Location, Package, ResourceIndex, Source};
use crate::pak::EntryFormat;
use shinki_emu_sdk::vfs::{self, Entry, Format, ReadCache, ReadOnlyVfs};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

struct Browser {
    index: ResourceIndex,
    entries: Vec<Entry>,
    locations: Vec<Location>,
    cache: ReadCache,
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

// Package entry names are labels, never paths to open on the host.
fn safe(name: &str) -> bool {
    vfs::valid_path(name) && !name.chars().any(char::is_control)
}

pub(crate) fn mount(root: &Path) -> io::Result<Box<dyn ReadOnlyVfs>> {
    let root = root.canonicalize()?;
    let resources = crate::session::resource_root("", &root).canonicalize()?;
    if !resources.starts_with(&root) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let index = match crate::discovery::discover_engine_image(&root) {
        Some((_, image)) => ResourceIndex::open_with_exe(resources, &image),
        None => ResourceIndex::open(resources),
    }
    .map_err(|_| invalid())?;
    Browser::new(index).map(|b| Box::new(b) as Box<dyn ReadOnlyVfs>)
}

impl Browser {
    fn new(index: ResourceIndex) -> io::Result<Self> {
        let mut entries = Vec::new();
        let mut locations = Vec::new();
        let mut budget = vfs::abi::VFS_MAX_READ;
        let mut names = HashSet::new();
        let mut add =
            |location: Location, path: String, size: u64, formats: Vec<Format>| -> io::Result<()> {
                if !names.insert(path.clone()) {
                    return Ok(());
                }
                if entries.len() >= vfs::abi::VFS_MAX_ENTRIES || !safe(&path) {
                    return Err(invalid());
                }
                budget = budget.checked_sub(path.len()).ok_or_else(invalid)?;
                entries.push(Entry {
                    id: entries.len() as u64,
                    path,
                    size,
                    formats,
                });
                locations.push(location);
                Ok(())
            };
        for (source, item) in index.sources.iter().enumerate() {
            match item {
                Source::Pak { name, pak, .. } => {
                    let label = name.replace(':', "_");
                    let label = if safe(&label) {
                        label
                    } else {
                        format!("pak-{source}")
                    };
                    let mut seen = HashSet::new();
                    for entry in 0..pak.entry_count() {
                        let meta = pak.entry_meta(entry).ok_or_else(invalid)?;
                        let loc = Location { source, entry };
                        let (genuine, leaf, size, formats) =
                            describe(entry, meta, &mut seen, |head| pak.read_prefix(entry, head));
                        add(
                            loc,
                            format!("archive/{label}.pak/{leaf}"),
                            size,
                            formats.clone(),
                        )?;
                        // Use the engine's own winner for named resources, including locale patches.
                        if let Some(actual) = genuine {
                            if index.locate(actual).ok() == Some(loc) {
                                add(loc, format!("logical/{actual}"), size, formats)?;
                            }
                        } else {
                            add(loc, format!("logical/{label}/{leaf}"), size, formats)?;
                        }
                    }
                }
                Source::Loose { name, path, .. } if safe(name) => {
                    add(
                        Location { source, entry: 0 },
                        format!("logical/{name}"),
                        path.metadata()?.len(),
                        vec![],
                    )?;
                }
                _ => {}
            }
        }
        if entries.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Self {
            index,
            entries,
            locations,
            cache: ReadCache::default(),
        })
    }
}

fn read_at(mut reader: impl Read + Seek, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read(dst)
}

impl ReadOnlyVfs for Browser {
    fn entries(&self) -> io::Result<Vec<Entry>> {
        Ok(self.entries.clone())
    }
    fn index(&self) -> io::Result<std::borrow::Cow<'_, [Entry]>> {
        Ok(std::borrow::Cow::Borrowed(&self.entries))
    }

    fn read(&self, id: u64, format: Format, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        let slot = usize::try_from(id).map_err(|_| invalid())?;
        let file = self.entries.get(slot).ok_or_else(invalid)?;
        let loc = &self.locations[slot];
        let index = &self.index;
        let source = &index.sources[loc.source];
        if format == Format::Raw {
            if offset >= file.size {
                return Ok(0);
            }
            return match source {
                Source::Pak { pak, .. } => match pak.as_ref() {
                    Package::Disk(pak, ..) => read_at(
                        pak.entry_reader(loc.entry).map_err(|_| invalid())?,
                        offset,
                        dst,
                    ),
                    Package::Embedded(pak) => read_at(
                        pak.entry_reader(loc.entry).map_err(|_| invalid())?,
                        offset,
                        dst,
                    ),
                },
                Source::Loose { path, .. } => read_at(File::open(path)?, offset, dst),
            };
        }
        if !file.formats.contains(&format) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.cache.read(id, format, offset, dst, || {
            let data = source.entry_bytes(loc.entry).map_err(|_| invalid())?;
            convert(format, data)
        })
    }
}

fn describe<'a>(
    entry: usize,
    meta: &'a crate::pak::PakEntryMeta,
    seen: &mut HashSet<String>,
    read: impl FnOnce(&mut [u8]) -> Result<usize, crate::LucaError>,
) -> (Option<&'a str>, String, u64, Vec<Format>) {
    let genuine = meta.name.as_deref().filter(|s| safe(s));
    let leaf = match genuine {
        Some(n) if seen.insert(n.to_owned()) => n.to_owned(),
        _ => {
            let mut fallback = format!("@{}-{}", meta.id, entry);
            while !seen.insert(fallback.clone()) {
                fallback.push('_');
            }
            fallback
        }
    };

    let size = u64::from(meta.length);
    let formats = if size > 64 << 20 {
        vec![]
    } else if size < 4 {
        vfs::formats_for(&leaf)
    } else {
        let mut head = [0; 4];
        match read(&mut head)
            .ok()
            .and_then(|_| EntryFormat::from_magic(&head))
        {
            Some(
                EntryFormat::Cz0
                | EntryFormat::Cz1
                | EntryFormat::Cz2
                | EntryFormat::Cz3
                | EntryFormat::Cz4,
            ) => vec![Format::Png],
            Some(EntryFormat::Ogg) => vec![Format::Wav],
            _ => vfs::formats_for(&leaf),
        }
    };
    (genuine, leaf, size, formats)
}
fn convert(format: Format, data: Vec<u8>) -> io::Result<Vec<u8>> {
    match format {
        Format::Png if crate::cz::CzVersion::from_magic(&data).is_some() => {
            let header = crate::cz::parse_header(&data).map_err(|_| invalid())?;
            if u64::from(header.width) * u64::from(header.height) > 16 << 20 {
                return Err(invalid());
            }
            let image = crate::cz::decode(&data).map_err(|_| invalid())?;
            vfs::png(image.width, image.height, &image.pixels)
        }
        Format::Wav if EntryFormat::from_magic(&data) == Some(EntryFormat::Ogg) => {
            let track = crate::audio::open_owned(data).map_err(|_| invalid())?;
            let rate = track.sample_rate();
            let channels = u16::try_from(track.channels()).map_err(|_| invalid())?;
            let mut pcm = Vec::new();
            for block in track {
                let block = block.map_err(|_| invalid())?;
                if pcm.len() + block.len() > 32 << 20 {
                    return Err(invalid());
                }
                pcm.extend(block);
            }
            vfs::wav(rate, channels, &pcm)
        }
        _ => vfs::convert(format, &data),
    }
}

// SAF trees use the same bounded PAK reader and codecs without materializing
// whole packages in the app's private storage.
struct TreePak {
    pak: crate::pak::Pak<vfs::FileTreeReader>,
    entries: Vec<Entry>,
    cache: ReadCache,
}

pub(crate) fn mount_tree(tree: vfs::FileTreeVfs) -> io::Result<Box<dyn ReadOnlyVfs>> {
    let mut files = tree.entries()?;
    files.retain(|e| {
        e.path.matches('/').count() <= super::MAX_DEPTH + 1
            && e.path.to_ascii_lowercase().ends_with(".pak")
    });
    files.sort_by_key(|e| {
        (
            super::is_locale_patch_path(Path::new(""), Path::new(&e.path)),
            e.path.clone(),
        )
    });
    let mut mounts = vfs::MountTable::default();
    for file in files {
        let Ok(pak) = crate::pak::Pak::from_reader(tree.open_id(file.id)?, file.size) else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for (i, meta) in pak.index().entries.iter().enumerate() {
            let (genuine, leaf, size, formats) = describe(i, meta, &mut seen, |head| {
                super::read_entry_prefix(&pak, i, head)
            });
            let path = if genuine.is_none() {
                format!("{}/{leaf}", file.path.trim_end_matches(".pak"))
            } else {
                leaf
            };
            entries.push(Entry {
                id: i as u64,
                path,
                size,
                formats,
            });
        }
        mounts.push(
            file.path,
            Box::new(TreePak {
                pak,
                entries,
                cache: ReadCache::default(),
            }),
        );
    }
    Ok(Box::new(mounts.finish()?))
}

impl ReadOnlyVfs for TreePak {
    fn entries(&self) -> io::Result<Vec<Entry>> {
        Ok(self.entries.clone())
    }
    fn index(&self) -> io::Result<std::borrow::Cow<'_, [Entry]>> {
        Ok(std::borrow::Cow::Borrowed(&self.entries))
    }
    fn read(&self, id: u64, format: Format, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        let slot = usize::try_from(id).map_err(|_| invalid())?;
        let entry = self.entries.get(slot).ok_or_else(invalid)?;
        if format == Format::Raw {
            if offset >= entry.size {
                return Ok(0);
            }
            return read_at(
                self.pak.entry_reader(slot).map_err(|_| invalid())?,
                offset,
                dst,
            );
        }
        if !entry.formats.contains(&format) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.cache.read(id, format, offset, dst, || {
            convert(
                format,
                self.pak
                    .entry_bytes(slot)
                    .map_err(|_| invalid())?
                    .into_owned(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{PAK_VARIANTS, PakEntry, PakPlan, build_pak, cz0_pixels};

    #[test]
    fn views_resolve_duplicates_preserve_ranges_and_decode_cz() {
        let dir = std::env::temp_dir().join(format!("luca-vfs-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for stem in ["a", "b"] {
            let plan = PakPlan::new(
                PAK_VARIANTS[0],
                vec![
                    PakEntry::new("hero", cz0_pixels(2, 1, |_, _| [1, 2, 3, 255])),
                    PakEntry::new("item", format!("{stem}234").into_bytes()),
                    PakEntry::new("../invalid", vec![1]),
                ],
            );
            std::fs::write(dir.join(format!("{stem}.pak")), build_pak(&plan)).unwrap();
        }
        let browser = crate::native::test_browser(&dir);
        let entries = browser.entries().unwrap();
        assert!(entries.iter().all(|e| safe(&e.path)));
        let get = |name: &str| entries.iter().find(|e| e.path == name).unwrap().id;
        let mut data = [0; 8];
        assert_eq!(
            browser
                .read(get("archive/a.pak/item"), Format::Raw, 0, &mut data)
                .unwrap(),
            4
        );
        assert_eq!(&data[..4], b"a234");
        let id = get("logical/item");
        assert_eq!(browser.read(id, Format::Raw, 0, &mut data).unwrap(), 4);
        assert_eq!(&data[..4], b"b234");
        assert_eq!(browser.read(id, Format::Raw, 3, &mut data).unwrap(), 1);
        assert_eq!(
            browser.read(id, Format::Raw, u64::MAX, &mut data).unwrap(),
            0
        );
        browser
            .read(get("logical/hero"), Format::Png, 0, &mut data)
            .unwrap();
        assert_eq!(&data, b"\x89PNG\r\n\x1a\n");
        drop(browser);
        for stem in ["a", "b"] {
            std::fs::remove_file(dir.join(format!("{stem}.pak"))).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a local game root in SHINKI_TEST_LUCA_ROOT"]
    fn installed_banks() {
        let root = std::env::var_os("SHINKI_TEST_LUCA_ROOT").unwrap();
        let browser = crate::native::test_browser(Path::new(&root));
        let entries = browser.entries().unwrap();
        eprintln!("{} entries across both views", entries.len());
        assert!(entries.iter().any(|e| e.path.starts_with("archive/")));
        for (prefix, format) in [("logical/", Format::Png), ("logical/", Format::Wav)] {
            let mut bytes = [0; 16];
            let expected = if format == Format::Png {
                b"\x89PNG"
            } else {
                b"RIFF"
            };
            let mut attempts = 0;
            let found = entries
                .iter()
                .filter(|e| e.path.starts_with(prefix) && e.formats.contains(&format))
                .take(10)
                .any(|e| {
                    attempts += 1;
                    assert!(browser.read(e.id, Format::Raw, 0, &mut bytes).unwrap() > 0);
                    assert_eq!(
                        browser.read(e.id, Format::Raw, e.size, &mut bytes).unwrap(),
                        0
                    );
                    browser
                        .read(e.id, format, 0, &mut bytes)
                        .is_ok_and(|n| n == 16 && bytes.starts_with(expected))
                });
            eprintln!("{prefix} {format:?}: {found} in {attempts} tries");
            assert!(found);
        }
    }
}
