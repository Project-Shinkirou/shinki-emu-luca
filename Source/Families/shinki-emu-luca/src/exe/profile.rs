//! Engine profile facts read from the executable: version resource, the
//! engine's own opcode mnemonic table, task registry names, task RTTI classes
//! and resource lookup templates.
//!
//! Every value comes from bounded, read-only scans of the image: the
//! NUL-terminated string pool in `.rdata`/`.data`, the pointer array that
//! indexes the opcode names, and the version resource. Nothing is executed or
//! mapped. A pattern the image does not declare leaves its element empty and
//! is listed in [`ProfileDiagnostics::unrecorded`] instead of being guessed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::error::LucaError;
use crate::exe::ExeImage;
use crate::exe::pe::Section;
use crate::exe::pe::{DEFAULT_STRING_BUDGET, DEFAULT_STRING_MAX, DEFAULT_STRING_MIN};
use crate::save::native::NativeVariant;
use crate::script::opcode::{self, Table};

/// Sections searched for engine strings and the opcode pointer table.
const PROFILE_SECTIONS: [&str; 2] = [".rdata", ".data"];
/// Shortest and longest engine inventory name accepted from strings.
const MIN_TEMPLATE_LEN: usize = 6;
const MAX_PROFILE_NAME: usize = 96;
/// Consecutive pointer entries needed before a run can be the opcode table.
const MIN_OPCODE_ENTRIES: usize = 20;
/// Longest mnemonic accepted through one pointer, excluding the NUL.
const MAX_OPCODE_NAME: usize = 64;
/// The one-byte opcode space holds at most this many mnemonics.
const MAX_OPCODES: usize = 256;
/// First mnemonic of every recorded engine table.
const FIRST_OPCODE_NAME: &str = "EQU";
/// Mnemonics that prove a pointer run is the instruction table.
const OPCODE_TABLE_MARKERS: [&str; 3] = ["GOTO", "END", "MESSAGE"];
/// Tail mnemonics kept in a separate pointer run after the main table.
const OPCODE_TABLE_TAIL: [&str; 3] = ["MANPU", "SCENARIO", "UNKNOWN"];
/// Engine default title literal stored next to the engine storage namespace in
/// the executable's default configuration strings.
const ENGINE_IDENTITY_LITERAL: &str = "LUCA System";
/// Longest accepted engine storage namespace directory name.
const MAX_STORAGE_NAMESPACE: usize = 32;
/// Prefix of the engine's task registry strings (`task::<Name>`).
const TASK_PREFIX: &str = "task::";
/// MSVC RTTI type descriptor prefixes for classes and structs.
const RTTI_PREFIXES: [&str; 2] = [".?AV", ".?AU"];
/// Class names nested below the engine's task namespace end with this part.
const RTTI_TASK_NAMESPACE: &str = "task";
const RTTI_SUFFIX: &str = "@@";
/// Suffixes of the engine's parameter table names. The table names live in
/// the engine's string pool and are keyed by entry name in `PARAM*.PAK`.
const PARAM_TABLE_SUFFIXES: [&str; 6] = [
    "_param",
    "_volume",
    "_used",
    "_adjust",
    "gallery",
    "mode",
];
/// Shortest and longest parameter table name accepted from strings.
const MIN_PARAM_TABLE_LEN: usize = 4;
const MAX_PARAM_TABLE_LEN: usize = 64;
/// Prefix and noun that tie a registered engine task to the boot-logo task.
const BOOT_TASK_PREFIX: &str = "Boot";
const BOOT_TASK_NOUN: &str = "logo";
/// Opcode `mov edx, imm32` used when boot screens pass an image word, and the
/// distance searched before it for an immediate wait-tick store.
const MOV_EDX_IMM32: u8 = 0xBA;
const BOOT_WAIT_WINDOW: usize = 32;
const MIN_BOOT_TICKS: u32 = 1;
/// Upper bound of one boot screen wait in 60 Hz ticks (ten seconds).
const MAX_BOOT_TICKS: u32 = 600;
/// Lowest negative integral double accepted from static data as a wait.
const MIN_DATA_HOLD_SECONDS: f64 = 10.0;
const MAX_DATA_HOLD_SECONDS: f64 = 600.0;
/// Title task RTTI class prefix and namespace suffix.
const TITLE_CLASS_PREFIX: &str = "c";
const TITLE_CLASS_NAMESPACE: &str = "@task@@";
const MAX_TITLE_CLASSES: usize = 16;
const MAX_TITLE_VTABLE_ENTRIES: usize = 1024;
const MAX_TITLE_FUNCTIONS: usize = 512;
const TITLE_CALL_DEPTH: u8 = 1;
const MAX_MENU_CLASSES: usize = 64;
const MAX_MENU_STRINGS: usize = 256;
const MAX_PDATA_ENTRIES: usize = 200_000;
/// REX prefixes that address the 32-bit extended registers without the
/// 64-bit operand-size bit.
const REX_32_PREFIXES: [u8; 3] = [0x41, 0x44, 0x45];
const MOV_R32_IMM32_BASE: u8 = 0xB8;
const MOV_R32_IMM32_LAST: u8 = 0xBF;
const CALL_REL32: u8 = 0xE8;
const MOV_R32_IMM32_LEN: usize = 5;
const MOV_R32_IMM32_REX_LEN: usize = 6;
/// Distinct 64-bit primes of the XXH64 algorithm. Engine code that validates
/// its newer save container embeds them; engines using the older container
/// digest through the platform cryptography API do not.
const XXH64_PRIME_CONSTANTS: [u64; 5] = [
    0x9E37_79B1_85EB_CA87,
    0xC2B2_AE3D_27D4_EB4F,
    0x1656_67B1_9E37_79F9,
    0x85EB_CA77_C2B2_AE63,
    0x27D4_EB2F_1656_67C5,
];
const XXH64_PRIME_MINIMUM: usize = 3;
/// Platform cryptography hash entry points present in the string pool of the
/// older save-container generation.
const CRYPTO_HASH_API_NAMES: [&str; 6] = [
    "CryptAcquireContextW",
    "CryptCreateHash",
    "CryptHashData",
    "CryptGetHashParam",
    "CryptDestroyHash",
    "CryptReleaseContext",
];
const CRYPTO_HASH_API_MINIMUM: usize = 2;

/// One boot-screen image word carried as an executable code immediate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLogoCodeRef {
    pub rva: u32,
    pub id: u16,
    pub nearby_ticks: Option<u32>,
}

/// One image word referenced from the code path of a registered title task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TitleImageRef {
    pub rva: u32,
    pub id: u16,
}

/// One audio-domain immediate referenced from a title task code path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TitleAudioRef {
    pub rva: u32,
    pub id: u32,
}

/// One task or title screen entry string referenced by a title task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleTaskRef {
    pub rva: u32,
    pub name: String,
}

/// Facts collected from one registered title task class and its direct
/// callees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleTaskClassFacts {
    pub name: String,
    pub image_refs: Vec<TitleImageRef>,
    pub audio_refs: Vec<TitleAudioRef>,
    pub task_refs: Vec<TitleTaskRef>,
}

/// Title-screen clues read from the executable's RTTI, vtable methods and
/// the direct callees of those methods.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleFacts {
    pub image_refs: Vec<TitleImageRef>,
    pub task_classes: Vec<TitleTaskClassFacts>,
    pub classes_matched: usize,
    pub vtable_entries: usize,
    pub scanned_functions: usize,
    /// Optional animation tick interval for title image sequences.
    pub animation_ticks: Option<u32>,
    /// Optional title transition length in engine ticks.
    pub transition_ticks: Option<u32>,
}

/// Facts collected from one system/menu task class and its direct callees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuClassFacts {
    pub name: String,
    pub image_refs: Vec<TitleImageRef>,
    pub audio_refs: Vec<TitleAudioRef>,
    pub task_refs: Vec<TitleTaskRef>,
    pub strings: Vec<String>,
}

/// System/menu task clues read from RTTI, vtable methods and their callees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuFacts {
    pub task_classes: Vec<MenuClassFacts>,
    pub classes_matched: usize,
    pub vtable_entries: usize,
    pub scanned_functions: usize,
}

/// Boot-screen clues read from an executable without disassembling it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootLogoFacts {
    pub code_refs: Vec<BootLogoCodeRef>,
    pub data_hold_ticks: Option<u32>,
}

/// Save-system facts read from the executable string pool and task RTTI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveFacts {
    /// Whether the engine exposes a quick-save action name.
    pub has_quick_save: bool,
    /// Whether an autosave indicator task/class is registered.
    pub has_autosave_indicator: bool,
    /// Slot numbers spelled literally as `data<NNN>.<ext>` in the image.
    pub literal_slots: Vec<u32>,
}

/// Fixed version facts of the executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineVersion {
    pub file_version: Option<[u16; 4]>,
    pub product_version: Option<[u16; 4]>,
    pub string_tables: usize,
    pub strings: usize,
    pub translations: usize,
}

/// Engine-level category of a task registry name.
///
/// The classification keys on the engine's naming structure observed in both
/// reference works; an unfamiliar name stays [`TaskCategory::Other`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskCategory {
    Boot,
    Title,
    Message,
    System,
    Other,
}

impl TaskCategory {
    pub const ALL: [Self; 5] = [
        Self::Boot,
        Self::Title,
        Self::Message,
        Self::System,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Title => "title",
            Self::Message => "message",
            Self::System => "system",
            Self::Other => "other",
        }
    }

    /// Category of one registry name such as `BootLogo` or `MessageWin`.
    pub fn of_task(name: &str) -> Self {
        if name.starts_with("Boot") {
            Self::Boot
        } else if name.contains("Title") {
            Self::Title
        } else if name.contains("Message") || name.starts_with("Dialog") {
            Self::Message
        } else if name.starts_with("System")
            || name.starts_with("Config")
            || name.starts_with("Save")
            || name.starts_with("Options")
            || name.contains("BackLog")
            || name.contains("ClearSave")
            || name.contains("Language")
        {
            Self::System
        } else {
            Self::Other
        }
    }
}

/// Difference between the executable's opcode table and the recorded one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpcodeDelta {
    /// Mnemonics in the recorded table.
    pub recorded: usize,
    /// Mnemonics read from the executable.
    pub exe: usize,
    /// Recorded mnemonics the executable table does not list.
    pub missing: Vec<String>,
    /// Executable mnemonics absent from the recorded table.
    pub added: Vec<String>,
    /// Positions where both tables hold different mnemonics.
    pub shifted: usize,
}

/// Elements of the engine profile and the string pool they were read from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileDiagnostics {
    pub strings_scanned: usize,
    /// Pattern groups the image did not declare, in a fixed order:
    /// `version`, `opcode_table`, `task_registry`, `task_rtti`,
    /// `resource_templates`.
    pub unrecorded: Vec<String>,
}

/// Engine facts extracted from one executable image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineProfile {
    version: Option<EngineVersion>,
    product_name: Option<String>,
    storage_namespace: Option<String>,
    native_save_variant: Option<NativeVariant>,
    opcodes: Option<Vec<String>>,
    tasks: Vec<String>,
    classes: Vec<String>,
    templates: Vec<String>,
    references: Vec<String>,
    param_tables: Vec<String>,
    package_languages: Vec<u16>,
    boot_facts: BootLogoFacts,
    title_facts: TitleFacts,
    menu_facts: MenuFacts,
    save_facts: SaveFacts,
    diagnostics: ProfileDiagnostics,
}

impl EngineProfile {
    /// Read the engine profile from an already parsed executable image.
    pub fn from_exe(image: &ExeImage) -> Result<Self, LucaError> {
        let strings = image.ascii_strings(
            Some(&PROFILE_SECTIONS),
            DEFAULT_STRING_MIN,
            DEFAULT_STRING_MAX,
            DEFAULT_STRING_BUDGET,
        );
        let version_info = image.version_info()?;
        let version = version_info.as_ref().map(|info| EngineVersion {
            file_version: info.fixed.map(|fixed| fixed.file_version),
            product_version: info.fixed.map(|fixed| fixed.product_version),
            string_tables: info.tables.len(),
            strings: info.tables.iter().map(|table| table.strings.len()).sum(),
            translations: info.translations.len(),
        });
        let product_name = version_info
            .as_ref()
            .and_then(|info| {
                info.string("ProductName")
                    .or_else(|| info.string("FileDescription"))
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            });
        let opcodes = opcode_table(image);
        let mut tasks = BTreeSet::new();
        let mut classes = BTreeSet::new();
        for text in &strings {
            if let Some(task) = task_registry_name(text) {
                tasks.insert(task.to_owned());
            }
            if let Some(class) = task_rtti_class(text) {
                classes.insert(class);
            }
        }
        let templates = template_names(&strings);
        let references = package_references(&strings);
        let param_tables = parameter_table_names(&strings);
        let mut package_languages = BTreeSet::new();
        for entry in image.resources().entries() {
            if entry
                .kind
                .name()
                .is_some_and(|kind| kind.eq_ignore_ascii_case(crate::exe::EMBEDDED_PAK_TYPE))
                && let Some(language) = entry.language.id()
                && let Ok(language) = u16::try_from(language)
                && language != 0
            {
                package_languages.insert(language);
            }
        }
        let boot_facts = boot_logo_facts(image);
        let title_facts = title_facts(image, &tasks, &classes);
        let menu_facts = menu_facts(image, &tasks, &classes);
        let save_facts = save_facts(&strings, &tasks, &classes);
        let native_save_variant = native_save_variant(&strings, image);

        let mut diagnostics = ProfileDiagnostics {
            strings_scanned: strings.len(),
            unrecorded: Vec::new(),
        };
        if version.is_none() {
            diagnostics.unrecorded.push("version".to_string());
        }
        if opcodes.is_none() {
            diagnostics.unrecorded.push("opcode_table".to_string());
        }
        if tasks.is_empty() {
            diagnostics.unrecorded.push("task_registry".to_string());
        }
        if classes.is_empty() {
            diagnostics.unrecorded.push("task_rtti".to_string());
        }
        if templates.is_empty() {
            diagnostics.unrecorded.push("resource_templates".to_string());
        }

        Ok(Self {
            version,
            product_name,
            storage_namespace: engine_storage_namespace(&strings),
            native_save_variant,
            opcodes,
            tasks: tasks.into_iter().collect(),
            classes: classes.into_iter().collect(),
            references,
            param_tables,
            package_languages: package_languages.into_iter().collect(),
            boot_facts,
            title_facts,
            menu_facts,
            save_facts,
            templates,
            diagnostics,
        })
    }

    pub fn version(&self) -> Option<&EngineVersion> {
        self.version.as_ref()
    }

    /// Product title read from the executable's version resource. Both
    /// reference executables carry the same title in their `.info` records;
    /// `None` when the resource or its title string is absent.
    pub fn product_name(&self) -> Option<&str> {
        self.product_name.as_deref()
    }

    /// Engine per-user storage namespace read from the default configuration
    /// string pair beside the engine identity literal; `None` when the
    /// executable does not expose that pair.
    pub fn storage_namespace(&self) -> Option<&str> {
        self.storage_namespace.as_deref()
    }

    /// Engine opcode mnemonics ordered by opcode number, when the image
    /// carries its pointer table.
    pub fn opcodes(&self) -> Option<&[String]> {
        self.opcodes.as_deref()
    }

    /// Script table built from the executable's own mnemonics.
    pub fn opcode_table(&self) -> Option<Table> {
        self.opcodes.as_ref().map(|names| Table::from_names(names))
    }

    /// How the executable's mnemonic table differs from the recorded one, or
    /// `None` when the table could not be read.
    pub fn opcode_delta(&self) -> Option<OpcodeDelta> {
        let exe = self.opcodes.as_ref()?;
        let recorded: Vec<String> = opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_string())
            .collect();
        let mut missing: Vec<String> = recorded
            .iter()
            .filter(|name| !exe.iter().any(|listed| listed == *name))
            .cloned()
            .collect();
        let mut added: Vec<String> = exe
            .iter()
            .filter(|name| !recorded.iter().any(|listed| listed == *name))
            .cloned()
            .collect();
        missing.sort();
        added.sort();
        let shifted = recorded
            .iter()
            .zip(exe.iter())
            .filter(|(left, right)| left != right)
            .count();
        Some(OpcodeDelta {
            recorded: recorded.len(),
            exe: exe.len(),
            missing,
            added,
            shifted,
        })
    }

    /// Sorted task registry names advertised by the executable (`task::<Name>`).
    pub fn tasks(&self) -> &[String] {
        &self.tasks
    }

    /// Sorted task class names from RTTI descriptors below the `task`
    /// namespace, stripped of their mangling prefix and suffix.
    pub fn classes(&self) -> &[String] {
        &self.classes
    }

    /// Sorted resource lookup templates found in the engine's string pool.
    pub fn templates(&self) -> &[String] {
        &self.templates
    }

    /// Package file names the executable itself references (`<name>.PAK`).
    ///
    /// Only the final path component is kept; wildcard and format patterns are
    /// rejected so `*.PAK` or `%s.PAK` never looks like a concrete package.
    pub fn package_references(&self) -> &[String] {
        &self.references
    }

    /// Sorted parameter table names (`_voice_param` etc) the executable
    /// declares in its string pool. They are matched against entry names of
    /// `PARAM*.PAK`; tables absent from a package are listed by the probe.
    pub fn param_tables(&self) -> &[String] {
        &self.param_tables
    }

    /// Boot-screen code immediates and static wait fallback read from the
    /// executable.
    pub fn boot_logo_facts(&self) -> &BootLogoFacts {
        &self.boot_facts
    }

    /// Image words referenced by the code path of the registered title task.
    pub fn title_facts(&self) -> &TitleFacts {
        &self.title_facts
    }

    /// System and menu task clues read from the executable's RTTI and code.
    pub fn menu_facts(&self) -> &MenuFacts {
        &self.menu_facts
    }

    /// Save-system facts read from the executable's string pool and RTTI.
    pub fn save_facts(&self) -> &SaveFacts {
        &self.save_facts
    }

    /// Native save container generation supported by the executable, derived
    /// from the hash implementation the image embeds: XXH64 constants select
    /// the newer container generation, platform cryptography hash entry points
    /// select the older one. `None` when the image carries neither feature.
    pub fn native_save_variant(&self) -> Option<NativeVariant> {
        self.native_save_variant
    }

    /// Synthetic profile carrying save-system facts for save-screen tests.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_save_profile(
        has_quick_save: bool,
        has_autosave_indicator: bool,
        literal_slots: &[u32],
    ) -> Self {
        Self::fixture_save_profile_with_variant(
            has_quick_save,
            has_autosave_indicator,
            literal_slots,
            None,
        )
    }

    /// Synthetic save profile with an explicit native save container
    /// generation for variant-selection tests.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_save_profile_with_variant(
        has_quick_save: bool,
        has_autosave_indicator: bool,
        literal_slots: &[u32],
        native_save_variant: Option<NativeVariant>,
    ) -> Self {
        Self {
            version: None,
            product_name: None,
            storage_namespace: None,
            native_save_variant,
            opcodes: None,
            tasks: Vec::new(),
            classes: Vec::new(),
            templates: Vec::new(),
            references: Vec::new(),
            param_tables: Vec::new(),
            package_languages: Vec::new(),
            boot_facts: BootLogoFacts::default(),
            title_facts: TitleFacts::default(),
            menu_facts: MenuFacts::default(),
            save_facts: SaveFacts {
                has_quick_save,
                has_autosave_indicator,
                literal_slots: literal_slots.to_vec(),
            },
            diagnostics: ProfileDiagnostics::default(),
        }
    }

    /// Synthetic profile carrying resource lookup templates for gallery tests.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_gallery_profile(templates: &[&str]) -> Self {
        Self {
            version: None,
            product_name: None,
            storage_namespace: None,
            native_save_variant: None,
            opcodes: None,
            tasks: Vec::new(),
            classes: Vec::new(),
            templates: templates.iter().map(|value| (*value).to_owned()).collect(),
            references: Vec::new(),
            param_tables: Vec::new(),
            package_languages: Vec::new(),
            boot_facts: BootLogoFacts::default(),
            title_facts: TitleFacts::default(),
            menu_facts: MenuFacts::default(),
            save_facts: SaveFacts::default(),
            diagnostics: ProfileDiagnostics::default(),
        }
    }

    /// Synthetic profile carrying title references, task routes and gallery
    /// templates for session-level gallery tests.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_title_gallery_profile(
        image_refs: &[u16],
        tasks: &[&str],
        templates: &[&str],
    ) -> Self {
        let mut profile = Self::fixture_title_profile_extended(image_refs, &[], tasks, None);
        profile.templates = templates.iter().map(|value| (*value).to_owned()).collect();
        profile
    }

    /// Synthetic profile carrying title routes plus audio-screen task, class
    /// and template facts for voice/music session tests.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_title_audio_profile(
        image_refs: &[u16],
        routes: &[&str],
        tasks: &[&str],
        classes: &[&str],
        templates: &[&str],
    ) -> Self {
        let mut profile = Self::fixture_title_profile_extended(image_refs, &[], routes, None);
        profile.tasks = tasks.iter().map(|value| (*value).to_owned()).collect();
        profile.classes = classes.iter().map(|value| (*value).to_owned()).collect();
        profile.templates = templates
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        profile
    }

    /// Synthetic profile carrying only title references, for asset-selection
    /// tests that must not depend on a real executable.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_title_profile(image_refs: &[u16]) -> Self {
        Self::fixture_title_profile_extended(image_refs, &[], &[], None)
    }

    /// Synthetic profile carrying title image, audio and task references for
    /// frontend tests that must not depend on a real executable.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_title_profile_extended(
        image_refs: &[u16],
        audio_ids: &[u32],
        tasks: &[&str],
        animation_ticks: Option<u32>,
    ) -> Self {
        let refs: Vec<TitleImageRef> = image_refs
            .iter()
            .enumerate()
            .map(|(index, id)| TitleImageRef {
                rva: index as u32,
                id: *id,
            })
            .collect();
        let audio_refs: Vec<TitleAudioRef> = audio_ids
            .iter()
            .enumerate()
            .map(|(index, id)| TitleAudioRef {
                rva: index as u32,
                id: *id,
            })
            .collect();
        let task_refs: Vec<TitleTaskRef> = tasks
            .iter()
            .enumerate()
            .map(|(index, name)| TitleTaskRef {
                rva: index as u32,
                name: (*name).to_owned(),
            })
            .collect();
        let title_facts = TitleFacts {
            classes_matched: usize::from(
                !refs.is_empty() || !audio_refs.is_empty() || !task_refs.is_empty(),
            ),
            vtable_entries: usize::from(
                !refs.is_empty() || !audio_refs.is_empty() || !task_refs.is_empty(),
            ),
            scanned_functions: usize::from(
                !refs.is_empty() || !audio_refs.is_empty() || !task_refs.is_empty(),
            ),
            image_refs: refs.clone(),
            task_classes: vec![TitleTaskClassFacts {
                name: "TitleMenu".to_string(),
                image_refs: refs,
                audio_refs,
                task_refs,
            }],
            animation_ticks,
            transition_ticks: animation_ticks,
        };
        Self {
            version: None,
            product_name: None,
            storage_namespace: None,
            native_save_variant: None,
            opcodes: None,
            tasks: vec!["TitleMenu".to_string()],
            classes: Vec::new(),
            templates: Vec::new(),
            references: Vec::new(),
            param_tables: Vec::new(),
            package_languages: Vec::new(),
            boot_facts: BootLogoFacts::default(),
            title_facts,
            menu_facts: MenuFacts::default(),
            save_facts: SaveFacts::default(),
            diagnostics: ProfileDiagnostics::default(),
        }
    }

    /// Resource name token derived from the registered boot-logo task.
    ///
    /// A task such as `BootLogo` contributes the lowercase noun after the
    /// `Boot` prefix when that noun names a logo; absence returns `None` so
    /// the caller records a fallback diagnostic instead of guessing.
    pub fn boot_logo_token(&self) -> Option<String> {
        for task in &self.tasks {
            let Some(rest) = task.strip_prefix(BOOT_TASK_PREFIX) else {
                continue;
            };
            if rest.is_empty()
                || !rest
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                continue;
            }
            let lower = rest.to_ascii_lowercase();
            if lower.contains(BOOT_TASK_NOUN) {
                return Some(lower);
            }
        }
        None
    }

    /// Resource languages attached to embedded `PAK` resources, sorted.
    pub fn package_languages(&self) -> &[u16] {
        &self.package_languages
    }

    /// Default language label derived from the executable's embedded package
    /// resources. `None` when no package language was declared.
    pub fn default_language(&self) -> Option<String> {
        self.package_languages.first().map(u16::to_string)
    }

    pub fn diagnostics(&self) -> &ProfileDiagnostics {
        &self.diagnostics
    }

    /// Whether the registry advertises `name`.
    pub fn has_task(&self, name: &str) -> bool {
        self.tasks.iter().any(|task| task == name)
    }

    /// Registry names of one category, in sorted order.
    pub fn tasks_in(&self, category: TaskCategory) -> Vec<&str> {
        self.tasks
            .iter()
            .filter(|task| TaskCategory::of_task(task) == category)
            .map(String::as_str)
            .collect()
    }

    /// Sorted map from category to registry name count.
    pub fn category_counts(&self) -> BTreeMap<TaskCategory, usize> {
        let mut counts = BTreeMap::new();
        for category in TaskCategory::ALL {
            counts.insert(category, 0usize);
        }
        for task in &self.tasks {
            *counts.entry(TaskCategory::of_task(task)).or_insert(0) += 1;
        }
        counts
    }
}

struct ClassCodeScan {
    image_refs: Vec<TitleImageRef>,
    audio_refs: Vec<TitleAudioRef>,
    task_refs: Vec<TitleTaskRef>,
    strings: Vec<String>,
}

fn class_vtable_functions(
    image: &ExeImage,
    text_start: u32,
    text_end: u32,
    needles: &[String],
) -> (usize, usize, Vec<u32>) {
    let mut classes_matched = 0usize;
    let mut vtable_entries = 0usize;
    let mut class_functions: Vec<u32> = Vec::new();
    for needle in needles {
        for descriptor_rva in find_rva_in_data_sections(image, needle.as_bytes()) {
            let Some(td_rva) = descriptor_rva.checked_sub(16) else {
                continue;
            };
            let col_pattern = td_rva.to_le_bytes();
            for hit_rva in find_rva_in_data_sections(image, &col_pattern) {
                let Some(col_rva) = hit_rva.checked_sub(12) else {
                    continue;
                };
                let Some(signature) = read_u32_rva(image, col_rva) else {
                    continue;
                };
                if signature > 1 {
                    continue;
                }
                if read_u32_rva(image, col_rva + 20) != Some(col_rva) {
                    continue;
                }
                let Some(class_descriptor) = read_u32_rva(image, col_rva + 16) else {
                    continue;
                };
                if image.rva_to_offset(class_descriptor).is_none() {
                    continue;
                }
                classes_matched += 1;
                let vtable_pattern = image
                    .image_base()
                    .wrapping_add(u64::from(col_rva))
                    .to_le_bytes();
                for hit in find_rva_in_data_sections(image, &vtable_pattern) {
                    let vt_rva = hit.saturating_add(8);
                    let mut entries = 0usize;
                    for index in 0..MAX_TITLE_VTABLE_ENTRIES {
                        let Some(slot) = vt_rva.checked_add((index * 8) as u32) else {
                            break;
                        };
                        let Some(value) = read_u64_rva(image, slot) else {
                            break;
                        };
                        if value == 0 || value < image.image_base() {
                            break;
                        }
                        let Ok(rva) = u32::try_from(value - image.image_base()) else {
                            break;
                        };
                        if !(text_start..text_end).contains(&rva) {
                            break;
                        }
                        entries += 1;
                        class_functions.push(rva);
                    }
                    vtable_entries += entries;
                }
            }
        }
    }
    class_functions.sort_unstable();
    class_functions.dedup();
    (classes_matched, vtable_entries, class_functions)
}

#[allow(clippy::too_many_arguments)]
fn scan_class_methods(
    image: &ExeImage,
    text: &Section,
    text_start: u32,
    text_end: u32,
    functions: &[(u32, u32)],
    class_functions: &[u32],
    nested_names: &BTreeSet<String>,
    globally_seen: &mut BTreeSet<u32>,
    collect_strings: bool,
) -> ClassCodeScan {
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut queue: VecDeque<(u32, u8)> = VecDeque::new();
    for function in class_functions {
        queue.push_back((*function, 0));
    }
    let mut image_earliest: BTreeMap<u16, u32> = BTreeMap::new();
    let mut audio_earliest: BTreeMap<u32, u32> = BTreeMap::new();
    let mut task_earliest: BTreeMap<String, u32> = BTreeMap::new();
    let mut string_earliest: BTreeMap<String, u32> = BTreeMap::new();
    while let Some((function, depth)) = queue.pop_front() {
        if seen.len() >= MAX_TITLE_FUNCTIONS || !seen.insert(function) {
            continue;
        }
        if !globally_seen.insert(function) {
            continue;
        }
        let Some((begin, end)) = function_range(functions, function) else {
            continue;
        };
        if begin != function {
            continue;
        }
        let Some(bytes) = text_slice(image, text, begin, end) else {
            continue;
        };
        if depth < TITLE_CALL_DEPTH {
            let mut at = 0usize;
            while at + MOV_R32_IMM32_LEN <= bytes.len() {
                if bytes[at] == CALL_REL32 {
                    let relative = i32::from_le_bytes([
                        bytes[at + 1],
                        bytes[at + 2],
                        bytes[at + 3],
                        bytes[at + 4],
                    ]);
                    let target = i64::from(begin) + at as i64 + 5 + i64::from(relative);
                    if let Ok(target) = u32::try_from(target)
                        && target >= text_start
                        && target < text_end
                        && function_range(functions, target)
                            .is_some_and(|(start, _)| start == target)
                        && !seen.contains(&target)
                        && !globally_seen.contains(&target)

                    {
                        queue.push_back((target, depth + 1));
                    }
                }
                at += 1;
            }
        }
        let mut at = 0usize;
        while at + 7 <= bytes.len() {
            if (bytes[at] == 0x48 || bytes[at] == 0x4C)
                && bytes[at + 1] == 0x8D
                && (bytes[at + 2] & 0xC7) == 0x05
            {
                let disp = i32::from_le_bytes([
                    bytes[at + 3],
                    bytes[at + 4],
                    bytes[at + 5],
                    bytes[at + 6],
                ]);
                let target = i64::from(begin) + at as i64 + 7 + i64::from(disp);
                if let Ok(target) = u32::try_from(target)
                    && let Some(text_value) = read_c_string_rva(image, target)
                {
                    let rva = begin.wrapping_add(at as u32);
                    if collect_strings && text_value.len() <= 128 {
                        string_earliest
                            .entry(text_value.clone())
                            .and_modify(|current| *current = (*current).min(rva))
                            .or_insert(rva);
                    }
                    let entry = if let Some(rest) = text_value.strip_prefix("task::") {
                        Some(rest.to_owned())
                    } else if nested_names.contains(&text_value) {
                        Some(text_value)
                    } else {
                        None
                    };
                    if let Some(name) = entry
                        && !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    {
                        task_earliest
                            .entry(name)
                            .and_modify(|current| *current = (*current).min(rva))
                            .or_insert(rva);
                    }
                }
            }
            at += 1;
        }
        let mut at = 0usize;
        while at < bytes.len() {
            let candidate = if (MOV_R32_IMM32_BASE..=MOV_R32_IMM32_LAST).contains(&bytes[at])
                && at + MOV_R32_IMM32_LEN <= bytes.len()
            {
                let value = u32::from_le_bytes([
                    bytes[at + 1],
                    bytes[at + 2],
                    bytes[at + 3],
                    bytes[at + 4],
                ]);
                Some((value, at))
            } else if at + MOV_R32_IMM32_REX_LEN <= bytes.len()
                && REX_32_PREFIXES.contains(&bytes[at])
                && (MOV_R32_IMM32_BASE..=MOV_R32_IMM32_LAST).contains(&bytes[at + 1])
            {
                let value = u32::from_le_bytes([
                    bytes[at + 2],
                    bytes[at + 3],
                    bytes[at + 4],
                    bytes[at + 5],
                ]);
                Some((value, at))
            } else {
                None
            };
            if let Some((value, at)) = candidate {
                let rva = begin.wrapping_add(at as u32);
                if (1..=u32::from(u16::MAX)).contains(&value) {
                    let id = value as u16;
                    image_earliest
                        .entry(id)
                        .and_modify(|current| *current = (*current).min(rva))
                        .or_insert(rva);
                } else if (0x1_0000..=0x00ff_ffff).contains(&value) {
                    audio_earliest
                        .entry(value)
                        .and_modify(|current| *current = (*current).min(rva))
                        .or_insert(rva);
                }
            }
            at += 1;
        }
    }
    let mut image_refs: Vec<TitleImageRef> = image_earliest
        .into_iter()
        .map(|(id, rva)| TitleImageRef { rva, id })
        .collect();
    image_refs.sort_by(|left, right| left.rva.cmp(&right.rva).then_with(|| left.id.cmp(&right.id)));
    let mut audio_refs: Vec<TitleAudioRef> = audio_earliest
        .into_iter()
        .map(|(id, rva)| TitleAudioRef { rva, id })
        .collect();
    audio_refs.sort_by(|left, right| left.rva.cmp(&right.rva).then_with(|| left.id.cmp(&right.id)));
    let mut task_refs: Vec<TitleTaskRef> = task_earliest
        .into_iter()
        .map(|(name, rva)| TitleTaskRef { rva, name })
        .collect();
    task_refs.sort_by(|left, right| left.rva.cmp(&right.rva).then_with(|| left.name.cmp(&right.name)));
    let mut string_list: Vec<(u32, String)> = string_earliest
        .into_iter()
        .map(|(text, rva)| (rva, text))
        .collect();
    string_list.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let strings: Vec<String> = string_list
        .into_iter()
        .take(MAX_MENU_STRINGS)
        .map(|(_, text)| text)
        .collect();
    ClassCodeScan {
        image_refs,
        audio_refs,
        task_refs,
        strings,
    }
}

fn title_facts(
    image: &ExeImage,
    tasks: &BTreeSet<String>,
    classes: &BTreeSet<String>,
) -> TitleFacts {
    if !image.is_pe32_plus() {
        return TitleFacts::default();
    }
    let Some(text) = image.section(".text") else {
        return TitleFacts::default();
    };
    let text_start = text.virtual_address;
    let text_end = text_start.saturating_add(text.virtual_size.max(text.raw_size));
    let title_tasks: Vec<&String> = tasks
        .iter()
        .filter(|task| TaskCategory::of_task(task) == TaskCategory::Title)
        .collect();
    if title_tasks.is_empty() {
        return TitleFacts::default();
    }
    let nested_title_names: BTreeSet<String> = classes
        .iter()
        .filter_map(|class| {
            let simple = class.split('@').next()?.strip_prefix(TITLE_CLASS_PREFIX)?;
            (TaskCategory::of_task(simple) == TaskCategory::Title).then(|| simple.to_owned())
        })
        .collect();

    let mut classes_matched = 0usize;
    let mut vtable_entries = 0usize;
    let mut per_class_vtables: Vec<(String, Vec<u32>)> = Vec::new();
    for task in title_tasks.into_iter().take(MAX_TITLE_CLASSES) {
        let class = format!("{TITLE_CLASS_PREFIX}{task}");
        let mut needles = Vec::new();
        for prefix in RTTI_PREFIXES {
            needles.push(format!("{prefix}{class}{TITLE_CLASS_NAMESPACE}"));
        }
        let (matched, entries, class_functions) =
            class_vtable_functions(image, text_start, text_end, &needles);
        classes_matched += matched;
        vtable_entries += entries;
        if !class_functions.is_empty() {
            per_class_vtables.push((task.clone(), class_functions));
        }
    }
    if per_class_vtables.is_empty() {
        return TitleFacts {
            image_refs: Vec::new(),
            task_classes: Vec::new(),
            classes_matched,
            vtable_entries,
            scanned_functions: 0,
            animation_ticks: None,
            transition_ticks: None,
        };
    }

    let functions = pdata_functions(image, text_start, text_end);
    let mut globally_seen: BTreeSet<u32> = BTreeSet::new();
    let mut task_classes: Vec<TitleTaskClassFacts> = Vec::new();
    for (class_name, class_functions) in per_class_vtables {
        let scan = scan_class_methods(
            image,
            text,
            text_start,
            text_end,
            &functions,
            &class_functions,
            &nested_title_names,
            &mut globally_seen,
            false,
        );
        task_classes.push(TitleTaskClassFacts {
            name: class_name,
            image_refs: scan.image_refs,
            audio_refs: scan.audio_refs,
            task_refs: scan.task_refs,
        });
    }
    task_classes.sort_by(|left, right| left.name.cmp(&right.name));
    let mut aggregated: BTreeMap<u16, u32> = BTreeMap::new();
    for class in &task_classes {
        for reference in &class.image_refs {
            aggregated
                .entry(reference.id)
                .and_modify(|current| *current = (*current).min(reference.rva))
                .or_insert(reference.rva);
        }
    }
    let mut image_refs: Vec<TitleImageRef> = aggregated
        .into_iter()
        .map(|(id, rva)| TitleImageRef { rva, id })
        .collect();
    image_refs.sort_by(|left, right| left.rva.cmp(&right.rva).then_with(|| left.id.cmp(&right.id)));
    TitleFacts {
        image_refs,
        task_classes,
        classes_matched,
        vtable_entries,
        scanned_functions: globally_seen.len(),
        animation_ticks: None,
        transition_ticks: None,
    }
}

fn menu_task_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        TaskCategory::of_task(name),
        TaskCategory::Title | TaskCategory::System
    ) || lower.contains("manual")
        || lower.contains("help")
        || lower.contains("language")
        || lower.contains("system")
}

fn menu_facts(image: &ExeImage, tasks: &BTreeSet<String>, classes: &BTreeSet<String>) -> MenuFacts {
    if !image.is_pe32_plus() {
        return MenuFacts::default();
    }
    let Some(text) = image.section(".text") else {
        return MenuFacts::default();
    };
    let text_start = text.virtual_address;
    let text_end = text_start.saturating_add(text.virtual_size.max(text.raw_size));
    let mut nested_names: BTreeSet<String> = BTreeSet::new();
    let mut class_names: BTreeSet<String> = BTreeSet::new();
    for task in tasks {
        if menu_task_name(task) {
            class_names.insert(format!("{TITLE_CLASS_PREFIX}{task}"));
            nested_names.insert(task.clone());
        }
    }
    for class in classes {
        let simple = class.split('@').next().unwrap_or(class);
        let Some(name) = simple.strip_prefix(TITLE_CLASS_PREFIX) else {
            continue;
        };
        if menu_task_name(name) {
            class_names.insert(class.clone());
            nested_names.insert(name.to_owned());
        }
    }
    if class_names.is_empty() {
        return MenuFacts::default();
    }
    let functions = pdata_functions(image, text_start, text_end);
    let mut globally_seen: BTreeSet<u32> = BTreeSet::new();
    let mut task_classes: Vec<MenuClassFacts> = Vec::new();
    let mut classes_matched = 0usize;
    let mut vtable_entries = 0usize;
    for class_name in class_names.into_iter().take(MAX_MENU_CLASSES) {
        let mut needles = Vec::new();
        for prefix in RTTI_PREFIXES {
            if class_name.contains('@') {
                needles.push(format!("{prefix}{class_name}{RTTI_SUFFIX}"));
            } else {
                needles.push(format!("{prefix}{class_name}{TITLE_CLASS_NAMESPACE}"));
            }
        }
        let (matched, entries, class_functions) =
            class_vtable_functions(image, text_start, text_end, &needles);
        classes_matched += matched;
        vtable_entries += entries;
        if class_functions.is_empty() {
            continue;
        }
        let scan = scan_class_methods(
            image,
            text,
            text_start,
            text_end,
            &functions,
            &class_functions,
            &nested_names,
            &mut globally_seen,
            true,
        );
        task_classes.push(MenuClassFacts {
            name: class_name,
            image_refs: scan.image_refs,
            audio_refs: scan.audio_refs,
            task_refs: scan.task_refs,
            strings: scan.strings,
        });
    }
    task_classes.sort_by(|left, right| left.name.cmp(&right.name));
    MenuFacts {
        task_classes,
        classes_matched,
        vtable_entries,
        scanned_functions: globally_seen.len(),
    }
}
fn read_c_string_rva(image: &ExeImage, rva: u32) -> Option<String> {
    let offset = image.rva_to_offset(rva)?;
    let bytes = image.bytes();
    let end_limit = bytes.len().min(offset.saturating_add(64));
    let window = bytes.get(offset..end_limit)?;
    let length = window.iter().position(|byte| *byte == 0)?;
    let slice = window.get(..length)?;
    if slice.len() < 3 || !slice.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
        return None;
    }
    std::str::from_utf8(slice).ok().map(str::to_owned)
}
fn find_rva_in_data_sections(image: &ExeImage, needle: &[u8]) -> Vec<u32> {
    let mut found = Vec::new();
    if needle.is_empty() {
        return found;
    }
    for section in image.sections() {
        if !PROFILE_SECTIONS.contains(&section.name.as_str()) {
            continue;
        }
        let bytes = section_raw(image, section);
        if bytes.len() < needle.len() {
            continue;
        }
        for (at, window) in bytes.windows(needle.len()).enumerate() {
            if window == needle {
                found.push(section.virtual_address.wrapping_add(at as u32));
            }
        }
    }
    found
}

fn section_raw<'a>(image: &'a ExeImage, section: &Section) -> &'a [u8] {
    let start = section.raw_pointer as usize;
    let end = start
        .saturating_add(section.raw_size as usize)
        .min(image.bytes().len());
    if start < end {
        &image.bytes()[start..end]
    } else {
        &[]
    }
}

fn read_u32_rva(image: &ExeImage, rva: u32) -> Option<u32> {
    let offset = image.rva_to_offset(rva)?;
    let bytes = image.bytes().get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64_rva(image: &ExeImage, rva: u32) -> Option<u64> {
    let offset = image.rva_to_offset(rva)?;
    let bytes = image.bytes().get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn pdata_functions(image: &ExeImage, text_start: u32, text_end: u32) -> Vec<(u32, u32)> {
    let Some(section) = image.section(".pdata") else {
        return Vec::new();
    };
    let bytes = section_raw(image, section);
    let mut functions = Vec::new();
    for chunk in bytes.as_chunks::<12>().0.iter().take(MAX_PDATA_ENTRIES) {
        let begin = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let end = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if begin >= text_start && begin < end && end <= text_end {
            functions.push((begin, end));
        }
    }
    functions.sort_unstable();
    functions.dedup();
    functions
}

fn function_range(functions: &[(u32, u32)], rva: u32) -> Option<(u32, u32)> {
    let point = functions.partition_point(|(begin, _)| *begin <= rva);
    let (begin, end) = *functions.get(point.checked_sub(1)?)?;
    (rva < end).then_some((begin, end))
}

fn text_slice<'a>(
    image: &'a ExeImage,
    text: &Section,
    begin: u32,
    end: u32,
) -> Option<&'a [u8]> {
    let offset = begin.checked_sub(text.virtual_address)? as usize;
    if offset >= text.raw_size as usize {
        return None;
    }
    let start = (text.raw_pointer as usize).checked_add(offset)?;
    let length = usize::try_from(end.checked_sub(begin)?).ok()?;
    if offset.checked_add(length)? > text.raw_size as usize {
        return None;
    }
    image.bytes().get(start..start.checked_add(length)?)
}

fn boot_logo_facts(image: &ExeImage) -> BootLogoFacts {
    let mut code_refs = Vec::new();
    let bytes = image.bytes();
    if let Some(section) = image.section(".text") {
        let start = section.raw_pointer as usize;
        let end = start
            .saturating_add(section.raw_size as usize)
            .min(bytes.len());
        if start < end {
            let text = &bytes[start..end];
            for at in 0..text.len().saturating_sub(5) {
                if text[at] != MOV_EDX_IMM32 {
                    continue;
                }
                let value = u32::from_le_bytes([
                    text[at + 1],
                    text[at + 2],
                    text[at + 3],
                    text[at + 4],
                ]);
                if value == 0 || value > u32::from(u16::MAX) {
                    continue;
                }
                let rva = section.virtual_address.wrapping_add(at as u32 + 1);
                let nearby_ticks = nearby_boot_wait(&text[..at]);
                code_refs.push(BootLogoCodeRef {
                    rva,
                    id: value as u16,
                    nearby_ticks,
                });
            }
        }
    }
    let data_hold_ticks = static_data_hold_ticks(image);
    BootLogoFacts {
        code_refs,
        data_hold_ticks,
    }
}

fn nearby_boot_wait(text: &[u8]) -> Option<u32> {
    let end = text.len();
    let start = end.saturating_sub(BOOT_WAIT_WINDOW);
    let mut found = None;
    let mut at = start;
    while at + 8 <= end {
        if text[at] == 0xC7 && text[at + 1] == 0x44 && text[at + 2] == 0x24 {
            let value = u32::from_le_bytes([
                text[at + 4],
                text[at + 5],
                text[at + 6],
                text[at + 7],
            ]);
            if (MIN_BOOT_TICKS..=MAX_BOOT_TICKS).contains(&value) {
                found = Some(value);
            }
        }
        at += 1;
    }
    found
}

fn static_data_hold_ticks(image: &ExeImage) -> Option<u32> {
    let bytes = image.bytes();
    let mut best: Option<u32> = None;
    for section in image.sections() {
        if !section.name.eq_ignore_ascii_case(".rdata") {
            continue;
        }
        let start = section.raw_pointer as usize;
        let end = start
            .saturating_add(section.raw_size as usize)
            .min(bytes.len());
        if start >= end {
            continue;
        }
        let (chunks, _) = bytes[start..end].as_chunks::<8>();
        for chunk in chunks {
            let value = f64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            if !value.is_finite()
                || value >= -MIN_DATA_HOLD_SECONDS
                || value < -MAX_DATA_HOLD_SECONDS
                || value.fract() != 0.0
            {
                continue;
            }
            let ticks = (-value) as u32;
            if best.is_none_or(|current| ticks > current) {
                best = Some(ticks);
            }
        }
    }
    best
}

/// `task::<Name>` where the suffix is a single C-like identifier.
fn task_registry_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(TASK_PREFIX)?;
    if rest.is_empty() {
        return None;
    }
    let mut bytes = rest.bytes();
    let first = bytes.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if !bytes.all(is_name_byte) {
        return None;
    }
    Some(rest)
}

/// RTTI type descriptor of a class defined below the engine task namespace.
///
/// MSVC mangles a class as `.?AV<Class>@<Outer>@task@@`; template instantiations
/// and lambdas carry characters outside identifiers and are ignored. The result
/// joins the class path below `task` with `@`.
fn task_rtti_class(text: &str) -> Option<String> {
    let rest = RTTI_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    let body = rest.strip_suffix(RTTI_SUFFIX)?;
    let mut parts: Vec<&str> = body.split('@').collect();
    let namespace = parts.pop()?;
    if namespace != RTTI_TASK_NAMESPACE || parts.is_empty() {
        return None;
    }
    for part in &parts {
        let mut bytes = part.bytes();
        let first = bytes.next()?;
        if !(first.is_ascii_alphabetic() || first == b'_') || !bytes.all(is_name_byte) {
            return None;
        }
    }
    Some(parts.join("@"))
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_path_byte(byte: u8) -> bool {
    is_name_byte(byte) || matches!(byte, b'%' | b'.' | b'/' | b'-')
}

/// First segment of a path-like resource template, when `text` has that shape.
fn path_template_head(text: &str) -> Option<&str> {
    if !(MIN_TEMPLATE_LEN..=MAX_PROFILE_NAME).contains(&text.len()) {
        return None;
    }
    if text.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    if !text.contains('/') || text.contains("//") {
        return None;
    }
    if !text.bytes().all(is_path_byte) {
        return None;
    }
    let head = text.split('/').next()?;
    if head.len() < 2 || !is_template_head(head) {
        return None;
    }
    if !text.ends_with('/') {
        let tail = text.rsplit('/').next().unwrap_or("");
        if tail.len() < 3 && !tail.contains('%') {
            return None;
        }
    }
    Some(head)
}

/// Namespace segment: an all-uppercase or all-lowercase word, or a capitalized
/// word. Mixed-case fragments from adjacent data are rejected.
fn is_template_head(head: &str) -> bool {
    let bytes = head.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    if !bytes.iter().all(|byte| is_name_byte(*byte)) {
        return false;
    }
    let rest = &bytes[1..];
    let all_upper = bytes[0].is_ascii_uppercase()
        && rest.iter().all(|byte| !byte.is_ascii_lowercase());
    let all_lower = bytes[0].is_ascii_lowercase()
        && rest.iter().all(|byte| !byte.is_ascii_uppercase());
    let capitalized = bytes[0].is_ascii_uppercase()
        && rest.first().is_some_and(|byte| byte.is_ascii_lowercase());
    all_upper || all_lower || capitalized
}

/// Whether `text` is a name-format template such as `data%03d.dat`.
///
/// The initial word is followed directly by at least one conversion; anything
/// between or after conversions stays inside identifier, `.` and `%`.
fn is_printf_name_template(text: &str) -> bool {
    if !(MIN_TEMPLATE_LEN..=MAX_PROFILE_NAME).contains(&text.len()) {
        return false;
    }
    let bytes = text.as_bytes();
    if text.contains('/') || bytes.iter().any(|byte| byte.is_ascii_whitespace()) {
        return false;
    }
    if !bytes
        .iter()
        .all(|byte| is_name_byte(*byte) || matches!(byte, b'%' | b'.'))
    {
        return false;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    let mut at = 1usize;
    while at < bytes.len() && is_name_byte(bytes[at]) {
        at += 1;
    }
    if at >= bytes.len() || bytes[at] != b'%' {
        return false;
    }
    let mut conversions = 0usize;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let Some(next) = conversion_end(bytes, at) else {
                return false;
            };
            conversions += 1;
            at = next;
            continue;
        }
        if !(is_name_byte(bytes[at]) || bytes[at] == b'.') {
            return false;
        }
        at += 1;
    }
    conversions > 0 && (text.contains('_') || text.contains('.') || text.contains("%0"))
}

/// End offset of the printf conversion starting at `at`, if one is spelled
/// there.
fn conversion_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut cursor = at + 1;
    while cursor < bytes.len() && matches!(bytes[cursor], b'-' | b'+' | b' ' | b'#' | b'0') {
        cursor += 1;
    }
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        cursor += 1;
    }
    if cursor < bytes.len() && bytes[cursor] == b'.' {
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
    }
    if cursor < bytes.len()
        && matches!(
            bytes[cursor],
            b'd' | b'i' | b'o' | b'u' | b'x' | b'X' | b's'
        )
    {
        Some(cursor + 1)
    } else {
        None
    }
}

/// Resource lookup templates from the engine string pool.
///
/// A path template keeps only namespaces that occur at least twice, so a
/// coincidental slash in adjacent bytes never becomes an inventory entry.
fn template_names(strings: &[String]) -> Vec<String> {
    let mut paths: Vec<&str> = Vec::new();
    let mut heads: BTreeMap<&str, usize> = BTreeMap::new();
    let mut templates: BTreeSet<String> = BTreeSet::new();
    for text in strings {
        if let Some(head) = path_template_head(text) {
            paths.push(text);
            *heads.entry(head).or_insert(0) += 1;
        } else if is_printf_name_template(text) {
            templates.insert(text.clone());
        }
    }
    for path in paths {
        let head = path.split('/').next().unwrap_or("");
        if heads.get(head).copied().unwrap_or(0) >= 2 {
            templates.insert(path.to_owned());
        }
    }
    templates.into_iter().collect()
}

fn image_contains(bytes: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && bytes.len() >= needle.len()
        && bytes.windows(needle.len()).any(|window| window == needle)
}

/// Native save container generation supported by the executable. The older
/// generation validates its container with a platform MD5 hash; the newer one
/// embeds the XXH64 implementation. Both fingerprints are generic engine code
/// features, not work identities.
fn native_save_variant(strings: &[String], image: &ExeImage) -> Option<NativeVariant> {
    let bytes = image.bytes();
    let xxh64_primes = XXH64_PRIME_CONSTANTS
        .iter()
        .filter(|prime| image_contains(bytes, &prime.to_le_bytes()))
        .count();
    if xxh64_primes >= XXH64_PRIME_MINIMUM {
        return Some(NativeVariant::Xxh64);
    }
    let crypto_apis = CRYPTO_HASH_API_NAMES
        .iter()
        .filter(|name| strings.iter().any(|text| text == *name))
        .count();
    if crypto_apis >= CRYPTO_HASH_API_MINIMUM {
        return Some(NativeVariant::Md5);
    }
    None
}

/// Save-system strings and task classes declared by the engine image.
fn save_facts(
    strings: &[String],
    tasks: &BTreeSet<String>,
    classes: &BTreeSet<String>,
) -> SaveFacts {
    let has_quick_save = strings.iter().any(|text| {
        matches!(
            text.as_str(),
            "QuickSave" | "Quick Save" | "QuickLoad" | "Quick Load"
        )
    });
    let has_autosave_indicator = tasks
        .iter()
        .chain(classes.iter())
        .any(|name| name.to_ascii_lowercase().contains("autosave"));
    let mut slots = BTreeSet::new();
    for text in strings {
        let Some(rest) = text.strip_prefix("data") else {
            continue;
        };
        let Some((digits, after)) = rest.split_once('.') else {
            continue;
        };
        if digits.len() != 3 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if !matches!(after, "dat" | "info" | "thm") {
            continue;
        }
        if let Ok(slot) = digits.parse::<u32>() {
            slots.insert(slot);
        }
    }
    SaveFacts {
        has_quick_save,
        has_autosave_indicator,
        literal_slots: slots.into_iter().collect(),
    }
}

/// Concrete package file names named by the engine string pool.
///
/// A reference is the final path component of a string ending in `.pak`
/// (case-insensitive) whose stem is an ASCII name; entries are unique by
/// case-insensitive spelling and returned sorted by that spelling.
fn package_references(strings: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for text in strings {
        let name = text.rsplit(['/', '\\']).next().unwrap_or(text);
        let Some(extension) = name.get(name.len().saturating_sub(4)..) else {
            continue;
        };
        if name.len() <= 4 || !extension.eq_ignore_ascii_case(".pak") {
            continue;
        }
        let stem = &name[..name.len() - 4];
        if !stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            found.push(name.to_owned());
        }
    }
    found.sort_by(|left, right| {
        left.to_ascii_lowercase()
            .cmp(&right.to_ascii_lowercase())
            .then_with(|| left.cmp(right))
    });
    found
}

/// Parameter table names advertised by the engine string pool.
///
/// A name is an underscore-prefixed ASCII identifier shorter than the profile
/// bound whose tail is one of the engine's recorded table suffixes.
fn parameter_table_names(strings: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for text in strings {
        if !(MIN_PARAM_TABLE_LEN..=MAX_PARAM_TABLE_LEN).contains(&text.len()) {
            continue;
        }
        if !text.starts_with('_')
            || !text.bytes().all(is_name_byte)
            || !PARAM_TABLE_SUFFIXES
                .iter()
                .any(|suffix| text.ends_with(suffix))
        {
            continue;
        }
        found.push(text.clone());
    }
    found.sort_by(|left, right| {
        left.to_ascii_lowercase()
            .cmp(&right.to_ascii_lowercase())
            .then_with(|| left.cmp(right))
    });
    found.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    found
}

/// Opcode mnemonics from the executable's own pointer table.
fn opcode_table(image: &ExeImage) -> Option<Vec<String>> {
    let bytes = image.bytes();
    let image_base = image.image_base();
    let pointer_size = if image.is_pe32_plus() { 8usize } else { 4usize };
    let mut best: Option<Vec<String>> = None;
    for section in image.sections() {
        if !PROFILE_SECTIONS
            .iter()
            .any(|name| section.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let start = section.raw_pointer as usize;
        let end = start
            .saturating_add(section.raw_size as usize)
            .min(bytes.len());
        let mut at = start;
        while at + pointer_size <= end {
            let mut values = Vec::new();
            let mut cursor = at;
            while cursor + pointer_size <= end {
                let Some(value) = read_pointer(bytes, cursor, pointer_size) else {
                    break;
                };
                // A null slot ends the run: it is not a string address.
                if value == 0 {
                    break;
                }
                let rva = if value >= image_base {
                    value.checked_sub(image_base)
                } else {
                    Some(value)
                };
                let Some(rva) = rva.and_then(|rva| u32::try_from(rva).ok()) else {
                    break;
                };
                let Some(text) = image.ascii_c_string(rva, MAX_OPCODE_NAME) else {
                    break;
                };
                values.push(text.to_owned());
                cursor += pointer_size;
            }
            if values.len() >= MIN_OPCODE_ENTRIES {
                if is_opcode_table(&values)
                    && best
                        .as_ref()
                        .is_none_or(|current| values.len() > current.len())
                {
                    best = Some(values);
                }
                at = cursor;
            } else {
                at += pointer_size;
            }
        }
    }
    let mut table = best?;
    for tail in OPCODE_TABLE_TAIL {
        if !table.iter().any(|name| name == tail) {
            table.push(tail.to_owned());
        }
    }
    if table.len() > MAX_OPCODES {
        return None;
    }
    Some(table)
}

fn is_opcode_table(values: &[String]) -> bool {
    values
        .first()
        .is_some_and(|name| name == FIRST_OPCODE_NAME)
        && OPCODE_TABLE_MARKERS
            .iter()
            .all(|marker| values.iter().any(|name| name == marker))
}

fn read_pointer(bytes: &[u8], at: usize, size: usize) -> Option<u64> {
    let raw = bytes.get(at..at + size)?;
    let mut value = 0u64;
    for (index, byte) in raw.iter().enumerate() {
        value |= u64::from(*byte) << (8 * index);
    }
    Some(value)
}

/// The engine default configuration stores its per-user storage namespace as
/// the plain string immediately preceding the engine identity literal in the
/// scanned string pool. Reject anything that is not a simple directory name.
fn engine_storage_namespace(strings: &[String]) -> Option<String> {
    let position = strings
        .iter()
        .position(|text| text == ENGINE_IDENTITY_LITERAL)?;
    let candidate = strings.get(position.checked_sub(1)?)?;
    if candidate.is_empty()
        || candidate.len() > MAX_STORAGE_NAMESPACE
        || !candidate
            .bytes()
            .all(|byte| is_name_byte(byte) || byte == b'-')
        || !candidate.bytes().any(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    Some(candidate.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exe::ResourceId;
    use crate::fixtures::{PePlan, PeResource, build_pe, version_info_resource};

    /// Place `texts` NUL-terminated one after another, recording the offset of
    /// each from the section start.
    fn string_pool(texts: &[&str]) -> (Vec<u8>, Vec<usize>) {
        let mut pool = Vec::new();
        let mut at = Vec::new();
        for text in texts {
            at.push(pool.len());
            pool.extend_from_slice(text.as_bytes());
            pool.push(0);
        }
        (pool, at)
    }

    /// Build an executable whose `.rdata` holds the given strings followed by
    /// an opcode pointer table when `opcodes` is non-empty.
    fn exe_image(
        pe32_plus: bool,
        image_base: u64,
        strings: &[&str],
        opcodes: &[&str],
        with_version: bool,
    ) -> ExeImage {
        // Both optional header layouts derive `.rdata` at the same RVA.
        const RDATA_RVA: u64 = 0x1000;
        let (mut rdata, _) = string_pool(strings);
        if !opcodes.is_empty() {
            let (table, table_at) = string_pool(opcodes);
            let start = rdata.len();
            rdata.extend_from_slice(&table);
            // Pointer run after the strings so every referenced mnemonic maps.
            while rdata.len() % 8 != 0 {
                rdata.push(0);
            }
            for (_text, offset) in opcodes.iter().zip(&table_at) {
                let va = image_base + RDATA_RVA + (start + offset) as u64;
                if pe32_plus {
                    rdata.extend_from_slice(&va.to_le_bytes());
                } else {
                    rdata.extend_from_slice(&(va as u32).to_le_bytes());
                }
            }
            // An unmapped pointer ends the run the way real images do, so the
            // zero padding that follows cannot extend it through the header.
            if pe32_plus {
                rdata.extend_from_slice(&0x00ff_ffffu64.to_le_bytes());
            } else {
                rdata.extend_from_slice(&0x00ff_ffffu32.to_le_bytes());
            }
        }
        let mut resources = Vec::new();
        if with_version {
            resources.push(PeResource {
                kind: ResourceId::Id(16),
                name: ResourceId::Id(1),
                language: 0x0409,
                data: version_info_resource(
                    [1, 2, 3, 4],
                    [5, 6, 7, 8],
                    &[(0x0409, 0x04b0, &[("FileVersion", "1.2.3.4")])],
                ),
            });
        }
        let plan = PePlan {
            pe32_plus,
            machine: if pe32_plus { 0x8664 } else { 0x014c },
            image_base,
            rdata,
            resources,
        };
        ExeImage::parse(build_pe(&plan)).expect("synthetic executable parses")
    }

    const OPCODE_NAMES: [&str; 22] = [
        "EQU", "EQUN", "EQUV", "ADD", "SUB", "MUL", "DIV", "MOD", "AND", "OR", "RANDOM", "VARSTR",
        "GOTO", "IFY", "IFN", "END", "MESSAGE", "SELECT", "WAIT", "TASK", "BGM", "SE",
    ];

    #[test]
    fn profile_reads_product_name_from_the_version_resource() {
        let resource = version_info_resource(
            [1, 2, 3, 4],
            [5, 6, 7, 8],
            &[(
                0x0409,
                0x04b0,
                &[
                    ("ProductName", "Fixture Product"),
                    ("FileDescription", "Fixture Description"),
                ],
            )],
        );
        let plan = PePlan {
            pe32_plus: true,
            machine: 0x8664,
            image_base: 0x0000_0001_4000_0000,
            rdata: Vec::new(),
            resources: vec![PeResource {
                kind: ResourceId::Id(16),
                name: ResourceId::Id(1),
                language: 0x0409,
                data: resource,
            }],
        };
        let image = ExeImage::parse(build_pe(&plan)).expect("synthetic executable parses");
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        assert_eq!(profile.product_name(), Some("Fixture Product"));
        let fallback = version_info_resource(
            [1, 2, 3, 4],
            [5, 6, 7, 8],
            &[(0x0409, 0x04b0, &[("FileDescription", "Fixture Description")])],
        );
        let plan = PePlan {
            pe32_plus: true,
            machine: 0x8664,
            image_base: 0x0000_0001_4000_0000,
            rdata: Vec::new(),
            resources: vec![PeResource {
                kind: ResourceId::Id(16),
                name: ResourceId::Id(1),
                language: 0x0409,
                data: fallback,
            }],
        };
        let image = ExeImage::parse(build_pe(&plan)).expect("fallback executable parses");
        let profile = EngineProfile::from_exe(&image).expect("fallback profile reads");
        assert_eq!(profile.product_name(), Some("Fixture Description"));
    }

    #[test]
    fn profile_reads_storage_namespace_beside_engine_identity() {
        let image = exe_image(
            true,
            0x0000_0001_4000_0000,
            &["FixtureVendor", "LUCA System", "task::TitleMenu"],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        assert_eq!(profile.storage_namespace(), Some("FixtureVendor"));

        let missing = exe_image(
            true,
            0x0000_0001_4000_0000,
            &["FixtureVendor", "task::TitleMenu"],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&missing).expect("profile reads");
        assert_eq!(profile.storage_namespace(), None);

        let invalid = exe_image(
            true,
            0x0000_0001_4000_0000,
            &["Bad/Vendor", "LUCA System"],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&invalid).expect("profile reads");
        assert_eq!(profile.storage_namespace(), None);
    }

    #[test]
    fn profile_is_read_from_exe_strings_and_rtti() {
        let strings = [
            "task::BootLogo",
            "task::TitleMenu",
            "task::MessageWin",
            "task::SystemMenu",
            "task::GameSpecific",
            "task::DebugConsole::Trace() ",
            ".?AVcBootLogo@task@@",
            ".?AVcTitleMenu@task@@",
            ".?AVcMessageWin@task@@",
            ".?AVcLabelSelect@cTitleMenu@task@@",
            ".?AVbad_alloc@std@@",
            ".?AV?$CCallback@VcTrophy@task@@UStats@@$0A@@@",
            "PARTS/FRAME%03d",
            "PARTS/MWIN_BASE",
            "script/org/%s.%s",
            "script/scr_txt/%s.txt",
            "data%03d.dat",
            "data%03d.info",
            "YYY/only_once",
            "random word with space",
        ];
        let image = exe_image(
            true,
            0x0000_0001_4000_0000,
            &strings,
            &OPCODE_NAMES,
            true,
        );
        let profile = EngineProfile::from_exe(&image).expect("profile reads");

        assert_eq!(
            profile.tasks(),
            [
                "BootLogo",
                "GameSpecific",
                "MessageWin",
                "SystemMenu",
                "TitleMenu",
            ]
            .map(String::from)
        );
        assert_eq!(
            profile.classes(),
            [
                "cBootLogo",
                "cLabelSelect@cTitleMenu",
                "cMessageWin",
                "cTitleMenu",
            ]
            .map(String::from)
        );
        assert_eq!(
            profile.templates(),
            [
                "PARTS/FRAME%03d",
                "PARTS/MWIN_BASE",
                "data%03d.dat",
                "data%03d.info",
                "script/org/%s.%s",
                "script/scr_txt/%s.txt",
            ]
            .map(String::from)
        );
        let counts = profile.category_counts();
        assert_eq!(counts[&TaskCategory::Boot], 1);
        assert_eq!(counts[&TaskCategory::Title], 1);
        assert_eq!(counts[&TaskCategory::Message], 1);
        assert_eq!(counts[&TaskCategory::System], 1);
        assert_eq!(counts[&TaskCategory::Other], 1);
        assert_eq!(profile.tasks_in(TaskCategory::Boot), ["BootLogo"]);
        assert!(profile.has_task("MessageWin"));
        assert!(!profile.has_task("Missing"));

        let opcodes = profile.opcodes().expect("opcode table found");
        assert_eq!(opcodes.len(), OPCODE_NAMES.len() + OPCODE_TABLE_TAIL.len());
        assert_eq!(&opcodes[..OPCODE_NAMES.len()], OPCODE_NAMES.as_slice());
        assert_eq!(&opcodes[OPCODE_NAMES.len()..], ["MANPU", "SCENARIO", "UNKNOWN"]);
        let table = profile.opcode_table().expect("table builds");
        assert_eq!(table.name(0), Some("EQU"));
        assert_eq!(table.name(16), Some("MESSAGE"));

        let version = profile.version().expect("version resource present");
        assert_eq!(version.file_version, Some([1, 2, 3, 4]));
        assert_eq!(version.product_version, Some([5, 6, 7, 8]));
        assert_eq!(version.string_tables, 1);
        assert_eq!(version.strings, 1);
        assert_eq!(version.translations, 1);
        assert_eq!(profile.product_name(), None);
        assert!(profile.diagnostics().unrecorded.is_empty());

        // A PE32 image with a different inventory derives different facts from
        // the same code path.
        let other = exe_image(
            false,
            0x0040_0000,
            &[
                "task::Extra",
                "task::SaveLoad",
                ".?AVcExtra@task@@",
                "image/PARTS.PAK",
                "image/resident",
            ],
            &OPCODE_NAMES,
            false,
        );
        let profile = EngineProfile::from_exe(&other).expect("profile reads");
        assert_eq!(profile.tasks(), ["Extra", "SaveLoad"].map(String::from));
        assert_eq!(profile.classes(), ["cExtra"].map(String::from));
        assert_eq!(
            profile.templates(),
            ["image/PARTS.PAK", "image/resident"].map(String::from)
        );
        assert_eq!(profile.diagnostics().unrecorded, ["version"]);
        assert!(profile.opcodes().is_some());
    }

    #[test]
    fn engine_profile_defaults_to_unrecorded_when_exe_lacks_patterns() {
        let image = exe_image(false, 0x0040_0000, &["alpha", "omega", "beta"], &[], false);
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        assert!(profile.version().is_none());
        assert!(profile.opcodes().is_none());
        assert!(profile.opcode_table().is_none());
        assert!(profile.opcode_delta().is_none());
        assert!(profile.tasks().is_empty());
        assert!(profile.classes().is_empty());
        assert!(profile.templates().is_empty());
        assert!(profile.param_tables().is_empty());
        assert!(profile.tasks_in(TaskCategory::Boot).is_empty());
        assert_eq!(
            profile.diagnostics().unrecorded,
            [
                "version",
                "opcode_table",
                "task_registry",
                "task_rtti",
                "resource_templates",
            ]
        );
        assert!(profile.diagnostics().strings_scanned >= 3);
    }

    #[test]
    fn parameter_table_names_are_read_from_strings() {
        let image = exe_image(
            true,
            0x0000_0001_4000_0000,
            &[
                "_voice_param",
                "_cggallery",
                "_cgmode",
                "_se_used",
                "_future_adjust",
                "_select_count",
                "_varname",
                "PARAM.PAK",
            ],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        assert_eq!(
            profile.param_tables(),
            [
                "_cggallery",
                "_cgmode",
                "_future_adjust",
                "_se_used",
                "_voice_param",
            ]
            .map(String::from)
        );
        let other = exe_image(
            false,
            0x0040_0000,
            &["_char_volume", "_samplevoice_volume", "unrelated"],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&other).expect("profile reads");
        assert_eq!(
            profile.param_tables(),
            ["_char_volume", "_samplevoice_volume"].map(String::from)
        );
    }

    #[test]
    fn package_references_keep_concrete_names_only() {
        let image = exe_image(
            true,
            0x0000_0001_4000_0000,
            &[
                "files/SCRIPT.PAK",
                "script.pak",
                "*.PAK",
                "image/%s.PAK",
                "data%03d.dat",
                "folder/PARTS.PAK",
            ],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        assert_eq!(
            profile.package_references(),
            ["PARTS.PAK", "SCRIPT.PAK"],
            "wildcards, format patterns and duplicate spellings are rejected"
        );
    }

    #[test]
    fn save_facts_read_quick_save_autosave_and_literal_slots() {
        let image = exe_image(
            true,
            0x0000_0001_4000_0000,
            &[
                "task::SaveLoad",
                ".?AVcAutosaveIndicator@task@@",
                "QuickSave",
                "data201.dat",
                "data201.info",
                "data201.thm",
                "data000.dat",
                "data%03d.dat",
            ],
            &[],
            false,
        );
        let profile = EngineProfile::from_exe(&image).expect("profile reads");
        let facts = profile.save_facts();
        assert!(facts.has_quick_save);
        assert!(facts.has_autosave_indicator);
        assert_eq!(facts.literal_slots, [0, 201]);
    }

    fn profile_with_raw_rdata(rdata: Vec<u8>) -> EngineProfile {
        let image = ExeImage::parse(build_pe(&PePlan {
            pe32_plus: true,
            machine: 0x8664,
            image_base: 0x0000_0001_4000_0000,
            rdata,
            resources: Vec::new(),
        }))
        .expect("synthetic image parses");
        EngineProfile::from_exe(&image).expect("profile reads")
    }

    #[test]
    fn native_save_variant_follows_executable_hash_features() {
        let empty = profile_with_raw_rdata(Vec::new());
        assert_eq!(empty.native_save_variant(), None);

        let mut two_primes = Vec::new();
        two_primes.extend_from_slice(&XXH64_PRIME_CONSTANTS[0].to_le_bytes());
        two_primes.extend_from_slice(&XXH64_PRIME_CONSTANTS[1].to_le_bytes());
        assert_eq!(
            profile_with_raw_rdata(two_primes).native_save_variant(),
            None,
            "isolated 64-bit constants are not enough evidence"
        );

        let mut xxh64 = Vec::new();
        for prime in XXH64_PRIME_CONSTANTS {
            xxh64.extend_from_slice(&prime.to_le_bytes());
        }
        assert_eq!(
            profile_with_raw_rdata(xxh64).native_save_variant(),
            Some(NativeVariant::Xxh64)
        );

        let (crypto, _) = string_pool(&[
            "CryptAcquireContextW",
            "CryptCreateHash",
            "CryptHashData",
            "CryptGetHashParam",
        ]);
        assert_eq!(
            profile_with_raw_rdata(crypto.clone()).native_save_variant(),
            Some(NativeVariant::Md5)
        );
        let single = string_pool(&["CryptCreateHash"]).0;
        assert_eq!(profile_with_raw_rdata(single).native_save_variant(), None);

        let mut both = Vec::new();
        for prime in XXH64_PRIME_CONSTANTS {
            both.extend_from_slice(&prime.to_le_bytes());
        }
        both.extend_from_slice(&crypto);
        assert_eq!(
            profile_with_raw_rdata(both).native_save_variant(),
            Some(NativeVariant::Xxh64),
            "the newer embedded digest takes precedence when both features exist"
        );
    }
}
