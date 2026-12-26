//! Read-only facts extracted from the game's executable: PE headers, section
//! table, resource tree, version information, bounded string reads and the
//! packages embedded in the `PAK` resource type.
//!
//! Parsing never maps or executes the image; every query works on the bytes
//! already held in memory and on the offsets derived from the section table.

pub(crate) mod packages;
pub mod pe;
pub mod profile;
pub mod resources;
pub mod version;

pub use pe::{
    DEFAULT_STRING_BUDGET, DEFAULT_STRING_MAX, DEFAULT_STRING_MIN, EmbeddedPackage, ExeImage,
    MAX_IMAGE_BYTES, Section,
};
pub use profile::{
    BootLogoCodeRef, BootLogoFacts, EngineProfile, EngineVersion, OpcodeDelta, ProfileDiagnostics,
    TaskCategory, TitleAudioRef, TitleFacts, TitleImageRef, TitleTaskClassFacts, TitleTaskRef,
};
pub use resources::{EMBEDDED_PAK_TYPE, ResourceEntry, ResourceId, ResourceTree};
pub use version::{FixedFileInfo, Translation, VersionInfo, VersionTable};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{
        PakEntry, PakPlan, PePlan, PeResource, build_pak, build_pe, version_info_resource,
    };
    use crate::pak::PakHeader;

    fn plan(
        pe32_plus: bool,
        image_base: u64,
        rdata: Vec<u8>,
        resources: Vec<PeResource>,
    ) -> PePlan {
        PePlan {
            pe32_plus,
            machine: if pe32_plus { 0x8664 } else { 0x014c },
            image_base,
            rdata,
            resources,
        }
    }

    #[test]
    fn pe_headers_and_sections_follow_both_optional_header_layouts() {
        let layouts = [
            (true, 0x0000_0001_4000_0000u64, b"alpha\0".to_vec(), 0x2000u32),
            (false, 0x0040_0000u64, vec![b'x'; 5000], 0x3000u32),
        ];
        for (pe32_plus, image_base, rdata, rsrc_rva) in layouts {
            let pe = plan(pe32_plus, image_base, rdata, Vec::new());
            let image = ExeImage::parse(build_pe(&pe)).expect("fixture image parses");

            assert_eq!(image.machine(), if pe32_plus { 0x8664 } else { 0x014c });
            assert_eq!(image.is_pe32_plus(), pe32_plus);
            assert_eq!(image.image_base(), image_base);
            assert_eq!(image.sections().len(), 2);
            assert_eq!(image.sections()[0].name, ".rdata");
            assert_eq!(image.sections()[0].virtual_address, 0x1000);
            assert_eq!(image.sections()[1].name, ".rsrc");
            assert_eq!(image.sections()[1].virtual_address, rsrc_rva);

            // Header addresses map one to one; section addresses map through
            // the raw pointer; unmapped addresses report None.
            assert_eq!(image.rva_to_offset(0x10), Some(0x10));
            assert_eq!(image.rva_to_offset(0x1000), Some(0x400));
            assert!(image.rva_to_offset(rsrc_rva).is_some(), "the resource section must map");
            assert_eq!(image.rva_to_offset(0x00ff_ffff), None);
        }

        let text = plan(true, 0x0000_0001_4000_0000, b"alpha\0omega\0".to_vec(), Vec::new());
        let image = ExeImage::parse(build_pe(&text)).expect("fixture image parses");
        assert_eq!(image.ascii_c_string(0x1000, 16), Some("alpha"));
        assert_eq!(image.ascii_c_string(0x1000, 4), None, "max_len excludes the NUL");
        assert_eq!(
            image.ascii_c_string(0x1000 + 6, 16),
            Some("omega"),
            "the second string resolves at its own rva"
        );
        // Addresses past the raw payload are not file data.
        assert_eq!(image.rva_to_offset(0x1000 + 0x200), None);
    }

    #[test]
    fn resource_tree_reads_named_and_id_entries() {
        let named = plan(
            true,
            0x0000_0001_4000_0000,
            Vec::new(),
            vec![
                PeResource {
                    kind: ResourceId::Name("PAK".to_string()),
                    name: ResourceId::Id(134),
                    language: 1041,
                    data: b"first".to_vec(),
                },
                PeResource {
                    kind: ResourceId::Id(16),
                    name: ResourceId::Id(1),
                    language: 1033,
                    data: b"second".to_vec(),
                },
            ],
        );
        let image = ExeImage::parse(build_pe(&named)).expect("fixture image parses");
        assert_eq!(image.resources().entries().len(), 2);

        let first = &image.resources().entries()[0];
        assert_eq!(first.kind, ResourceId::Name("PAK".to_string()));
        assert_eq!(first.name, ResourceId::Id(134));
        assert_eq!(first.language, ResourceId::Id(1041));
        assert_eq!(first.size, 5);
        assert_eq!(first.code_page, 0);
        assert_eq!(image.resource_bytes(first).expect("readable"), b"first");
        assert_eq!(image.rva_to_offset(first.rva), Some(first.offset));

        let second = &image.resources().entries()[1];
        assert_eq!(second.kind, ResourceId::Id(16));
        assert_eq!(second.name, ResourceId::Id(1));
        assert_eq!(second.language, ResourceId::Id(1033));
        assert_eq!(image.resource_bytes(second).expect("readable"), b"second");
        assert_eq!(image.resources().by_kind(&ResourceId::Id(16)).count(), 1);
        assert_eq!(image.resources().by_kind(&ResourceId::Id(99)).count(), 0);

        let named_plan = plan(
            false,
            0x0040_0000,
            Vec::new(),
            vec![
                PeResource {
                    kind: ResourceId::Name("CUSTOM".to_string()),
                    name: ResourceId::Name("显示名".to_string()),
                    language: 2052,
                    data: b"third".to_vec(),
                },
                PeResource {
                    kind: ResourceId::Id(3),
                    name: ResourceId::Id(9),
                    language: 0,
                    data: b"fourth".to_vec(),
                },
            ],
        );
        let image = ExeImage::parse(build_pe(&named_plan)).expect("fixture image parses");
        assert_eq!(image.resources().entries().len(), 2);
        let custom = &image.resources().entries()[0];
        assert_eq!(custom.kind, ResourceId::Name("CUSTOM".to_string()));
        assert_eq!(custom.name, ResourceId::Name("显示名".to_string()));
        assert_eq!(custom.language, ResourceId::Id(2052));
        assert_eq!(image.resource_bytes(custom).expect("readable"), b"third");
        let icon = &image.resources().entries()[1];
        assert_eq!(icon.kind, ResourceId::Id(3));
        assert_eq!(icon.name, ResourceId::Id(9));
        assert_eq!(icon.language, ResourceId::Id(0));
        assert_eq!(image.resource_bytes(icon).expect("readable"), b"fourth");
    }

    #[test]
    fn version_info_reads_fixed_and_string_tables() {
        let resource = version_info_resource(
            [1, 2, 3, 4],
            [1, 2, 3, 4],
            &[(0x0409, 0x04b0, &[("CompanyName", "Acme"), ("FileVersion", "1.2.3.4")])],
        );
        let single = plan(
            true,
            0x0000_0001_4000_0000,
            Vec::new(),
            vec![PeResource {
                kind: ResourceId::Id(16),
                name: ResourceId::Id(1),
                language: 0x0409,
                data: resource,
            }],
        );
        let image = ExeImage::parse(build_pe(&single)).expect("fixture image parses");
        let info = image
            .version_info()
            .expect("version resource parses")
            .expect("version resource exists");
        let fixed = info.fixed.expect("fixed part is present");
        assert_eq!(fixed.file_version, [1, 2, 3, 4]);
        assert_eq!(fixed.product_version, [1, 2, 3, 4]);
        assert_eq!(fixed.flags_mask, 0x3f);
        assert_eq!(fixed.flags, 0);
        assert_eq!(fixed.os, 0x0001_0004);
        assert_eq!(fixed.file_type, 1);
        assert_eq!(fixed.subtype, 0);
        assert_eq!(info.tables.len(), 1);
        let table = &info.tables[0];
        assert_eq!(table.key, "040904b0");
        assert_eq!(table.language, Some(0x0409));
        assert_eq!(table.code_page, Some(0x04b0));
        assert_eq!(
            table.strings,
            vec![
                ("CompanyName".to_string(), "Acme".to_string()),
                ("FileVersion".to_string(), "1.2.3.4".to_string()),
            ]
        );
        assert_eq!(
            info.translations,
            vec![Translation {
                language: 0x0409,
                code_page: 0x04b0,
            }]
        );
        assert_eq!(info.string("FileVersion"), Some("1.2.3.4"));
        assert_eq!(info.string("companyname"), Some("Acme"));
        assert_eq!(info.string("Missing"), None);

        let resource = version_info_resource(
            [3, 0, 1, 0],
            [9, 9, 9, 9],
            &[
                (0x0411, 0x04b0, &[("ProductName", "二作目")]),
                (0x0004, 0x04b0, &[("ProductVersion", "9.9.9.9")]),
            ],
        );
        let multi = plan(
            false,
            0x0040_0000,
            Vec::new(),
            vec![PeResource {
                kind: ResourceId::Id(16),
                name: ResourceId::Id(1),
                language: 0x0411,
                data: resource,
            }],
        );
        let image = ExeImage::parse(build_pe(&multi)).expect("fixture image parses");
        let info = image
            .version_info()
            .expect("version resource parses")
            .expect("version resource exists");
        let fixed = info.fixed.expect("fixed part is present");
        assert_eq!(fixed.file_version, [3, 0, 1, 0]);
        assert_eq!(fixed.product_version, [9, 9, 9, 9]);
        assert_eq!(info.tables.len(), 2);
        assert_eq!(info.tables[0].key, "041104b0");
        assert_eq!(info.tables[0].strings, vec![("ProductName".to_string(), "二作目".to_string())]);
        assert_eq!(info.tables[1].key, "000404b0");
        assert_eq!(
            info.tables[1].strings,
            vec![("ProductVersion".to_string(), "9.9.9.9".to_string())]
        );
        assert_eq!(info.translations.len(), 2);
        assert_eq!(info.translations[1].language, 0x0004);
        assert_eq!(info.string("productversion"), Some("9.9.9.9"));

        // An image with no version resource reports None rather than failing.
        let plain = plan(false, 0x0040_0000, Vec::new(), Vec::new());
        let plain = ExeImage::parse(build_pe(&plain)).expect("fixture image parses");
        assert!(plain.version_info().expect("no error").is_none());
    }

    #[test]
    fn embedded_pak_headers_parse_without_executing_the_game() {
        // Guards against a parser that reaches outside the supplied bytes:
        // every embedded package must be decoded purely from the resource
        // data, with no loader, no mapped image and no process side effects.
        let first = build_pak(&PakPlan {
            flags: 0x080b_0601,
            block_size: 2048,
            id_start: 1,
            subdir: None,
            entries: vec![
                PakEntry::new("alpha.cso", b"one".to_vec()),
                PakEntry::new("alpha.layout", b"two".to_vec()),
            ],
        });
        let second = build_pak(&PakPlan {
            flags: 0x1030_0602,
            block_size: 2048,
            id_start: 64000,
            subdir: Some("ui".to_string()),
            entries: vec![PakEntry::new("frame", b"image".to_vec())],
        });
        let single = build_pak(&PakPlan {
            flags: 0x0000_0600,
            block_size: 2048,
            id_start: 1000,
            subdir: None,
            entries: vec![PakEntry::new("only", b"data".to_vec())],
        });

        let first_plan = plan(
            true,
            0x0000_0001_4000_0000,
            Vec::new(),
            vec![
                PeResource {
                    kind: ResourceId::Name("PAK".to_string()),
                    name: ResourceId::Id(134),
                    language: 1041,
                    data: first.clone(),
                },
                PeResource {
                    kind: ResourceId::Name("PAK".to_string()),
                    name: ResourceId::Id(135),
                    language: 1041,
                    data: second.clone(),
                },
                PeResource {
                    kind: ResourceId::Name("PAK_NOTE".to_string()),
                    name: ResourceId::Id(7),
                    language: 1041,
                    data: b"not a package".to_vec(),
                },
            ],
        );
        let image = ExeImage::parse(build_pe(&first_plan)).expect("fixture image parses");
        let packages = image.embedded_packages().expect("embedded packages parse");
        assert_eq!(packages.len(), 2, "only the PAK resource type is embedded");

        let expected = PakHeader::parse(&first).expect("fixture header");
        assert_eq!(packages[0].header, expected);
        assert_eq!(packages[0].entry.name, ResourceId::Id(134));
        assert_eq!(packages[0].entry.language, ResourceId::Id(1041));
        assert_eq!(packages[0].header.flags, 0x080b_0601);
        assert_eq!(packages[0].header.entry_count, 2);
        assert_eq!(packages[0].header.id_start, 1);
        assert_eq!(packages[0].header.block_size, 2048);
        assert_eq!(packages[0].bytes(&image).expect("bytes"), &first[..]);
        let pak = packages[0].open(&image).expect("embedded package opens");
        assert_eq!(pak.entry_count(), 2);
        assert_eq!(pak.header(), &expected);
        assert_eq!(packages[0].pre.as_deref(), Some(pak.pre()));
        assert_eq!(pak.entry_name(0), Some("alpha.cso"));
        assert_eq!(pak.entry_bytes(0).expect("readable").as_ref(), &b"one"[..]);
        assert_eq!(pak.entry_bytes(1).expect("readable").as_ref(), &b"two"[..]);

        let expected = PakHeader::parse(&second).expect("fixture header");
        assert_eq!(packages[1].header, expected);
        assert_eq!(packages[1].header.id_start, 64000);
        assert!(packages[1].header.subdir_offset != 0);
        assert_eq!(packages[1].bytes(&image).expect("bytes"), &second[..]);
        let pak = packages[1].open(&image).expect("embedded package opens");
        assert_eq!(pak.entry_count(), 1);
        assert_eq!(pak.subdir(), Some("ui"));
        assert_eq!(pak.entry_bytes(0).expect("readable").as_ref(), &b"image"[..]);

        // A second parse of the same bytes yields identical results, and a
        // package with a single pre-data word is handled the same way.
        let again = ExeImage::parse(build_pe(&first_plan)).expect("fixture image parses");
        let repeated = again.embedded_packages().expect("embedded packages parse");
        assert_eq!(repeated[0].header, packages[0].header);
        assert_eq!(repeated[0].pre, packages[0].pre);

        let single_plan = plan(
            false,
            0x0040_0000,
            Vec::new(),
            vec![PeResource {
                kind: ResourceId::Name("PAK".to_string()),
                name: ResourceId::Id(134),
                language: 1041,
                data: single.clone(),
            }],
        );
        let image = ExeImage::parse(build_pe(&single_plan)).expect("fixture image parses");
        let packages = image.embedded_packages().expect("embedded packages parse");
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].header.id_start, 1000);
        assert_eq!(packages[0].header.flags, 0x0600);
        assert_eq!(packages[0].pre.as_ref().map(Vec::len), Some(1));
        let pak = packages[0].open(&image).expect("embedded package opens");
        assert_eq!(pak.entry_count(), 1);
        assert_eq!(pak.entry_name(0), Some("only"));
    }

    #[test]
    fn malformed_images_are_rejected_without_panicking() {
        let valid_plan = plan(
            true,
            0x0000_0001_4000_0000,
            b"alpha\0".to_vec(),
            vec![PeResource {
                kind: ResourceId::Name("PAK".to_string()),
                name: ResourceId::Id(134),
                language: 1041,
                data: vec![0u8; 512],
            }],
        );
        let valid = build_pe(&valid_plan);

        let invalid = |bytes: Vec<u8>| {
            let error = ExeImage::parse(bytes).expect_err("malformed image must be rejected");
            assert!(matches!(error, crate::LucaError::Invalid(_)), "{error}");
        };

        invalid(Vec::new());
        invalid(b"not an executable".to_vec());
        invalid(valid[..0x90].to_vec());
        let mut bad_signature = valid.clone();
        bad_signature[0x80] = b'X';
        invalid(bad_signature);
        let mut bad_magic = valid.clone();
        let optional = 0x80 + 24;
        bad_magic[optional..optional + 2].copy_from_slice(&0x9999u16.to_le_bytes());
        invalid(bad_magic);

        // Truncating the image leaves the resource directory and its data
        // outside the bytes that remain.
        let mut truncated = valid.clone();
        truncated.truncate(valid.len() / 2);
        invalid(truncated);

        // A resource directory claiming entries past its own region fails
        // while walking the tree.
        let mut raw = vec![0u8; 16];
        raw[14..16].copy_from_slice(&0xffffu16.to_le_bytes());
        let error = super::resources::ResourceTree::parse(&raw, 0, raw.len() as u32, |rva| {
            Some(rva as usize)
        })
        .expect_err("oversized directory must be rejected");
        assert!(matches!(error, crate::LucaError::Invalid(_)), "{error}");

        // A leaf directly at the type level does not match the three-level
        // layout.
        let mut flat = vec![0u8; 40];
        flat[14..16].copy_from_slice(&1u16.to_le_bytes());
        flat[16..20].copy_from_slice(&3u32.to_le_bytes());
        flat[20..24].copy_from_slice(&16u32.to_le_bytes());
        let error = super::resources::ResourceTree::parse(&flat, 0, flat.len() as u32, |rva| {
            Some(rva as usize)
        })
        .expect_err("flat resource layout must be rejected");
        assert!(matches!(error, crate::LucaError::Invalid(_)), "{error}");

        // Version resources with broken headers, keys or values fail cleanly.
        let version = version_info_resource(
            [1, 0, 0, 0],
            [1, 0, 0, 0],
            &[(0x0409, 0x04b0, &[("CompanyName", "Acme")])],
        );
        let empty = VersionInfo::parse(&[]);
        assert!(matches!(empty, Err(crate::LucaError::Invalid(_))));
        let short = VersionInfo::parse(&version[..10]);
        assert!(matches!(short, Err(crate::LucaError::Invalid(_))));
        let mut zero_len = version.clone();
        zero_len[0..2].copy_from_slice(&0u16.to_le_bytes());
        assert!(matches!(
            VersionInfo::parse(&zero_len),
            Err(crate::LucaError::Invalid(_))
        ));
        let mut wrong_key = version.clone();
        wrong_key[6] = b'X';
        wrong_key[7] = 0;
        assert!(matches!(
            VersionInfo::parse(&wrong_key),
            Err(crate::LucaError::Invalid(_))
        ));
        let mut wrong_fixed = version.clone();
        wrong_fixed[40..44].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            VersionInfo::parse(&wrong_fixed),
            Err(crate::LucaError::Invalid(_))
        ));
        let mut truncated_version = version;
        truncated_version.truncate(64);
        assert!(matches!(
            VersionInfo::parse(&truncated_version),
            Err(crate::LucaError::Invalid(_))
        ));
    }

    #[test]
    fn string_scan_and_lookup_respect_bounds_and_budget() {
        let rdata = b"\0\0alpha\0\0beta\0x\0gamma\0delta_long_name\0".to_vec();
        let resource_data = b"resourcedata\0".to_vec();
        let pe = plan(
            true,
            0x0000_0001_4000_0000,
            rdata,
            vec![PeResource {
                kind: ResourceId::Id(10),
                name: ResourceId::Id(1),
                language: 0x0409,
                data: resource_data,
            }],
        );
        let image = ExeImage::parse(build_pe(&pe)).expect("fixture image parses");

        let rdata_only = image.ascii_strings(Some(&[".rdata"]), 4, 64, 1 << 20);
        assert_eq!(rdata_only, vec!["alpha", "beta", "gamma", "delta_long_name"]);

        let longer = image.ascii_strings(Some(&[".rdata"]), 6, 64, 1 << 20);
        assert_eq!(longer, vec!["delta_long_name"]);

        let shorter = image.ascii_strings(Some(&[".rdata"]), 4, 5, 1 << 20);
        assert_eq!(shorter, vec!["alpha", "beta", "gamma"]);

        let all = image.ascii_strings(None, 4, 64, 1 << 20);
        assert!(all.contains(&"alpha".to_string()));
        assert!(all.contains(&"resourcedata".to_string()));

        let resources_only = image.ascii_strings(Some(&[".rsrc"]), 8, 64, 1 << 20);
        assert!(resources_only.contains(&"resourcedata".to_string()));
        assert!(!resources_only.contains(&"alpha".to_string()));

        // The budget stops the scan after the first NUL-terminated run.
        let bounded = image.ascii_strings(Some(&[".rdata"]), 4, 64, 8);
        assert_eq!(bounded, vec!["alpha"]);
        let nothing = image.ascii_strings(Some(&[".rdata"]), 4, 64, 0);
        assert!(nothing.is_empty());
        let inverted = image.ascii_strings(Some(&[".rdata"]), 9, 4, 1 << 20);
        assert!(inverted.is_empty());

        // Direct reads stop at the requested bound and reject non-strings.
        assert_eq!(image.ascii_c_string(0x1000 + 2, 5), Some("alpha"));
        assert_eq!(image.ascii_c_string(0x1000 + 2, 4), None);
        assert_eq!(image.ascii_c_string(0x1000, 8), None, "empty run is not a string");
        assert_eq!(image.ascii_c_string(0x00ff_ffff, 8), None);
        assert_eq!(
            image.ascii_c_string(0x1000 + 2, 64),
            Some("alpha"),
            "the scan stops at the NUL"
        );
    }
}
