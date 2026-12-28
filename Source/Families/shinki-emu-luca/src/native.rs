//! Core ABI lifecycle and status mapping.
//!
//! Handles are opaque nonzero identifiers stored in a process-lifetime
//! registry. `close` removes the registry entry, so a repeated close on the
//! same handle is a no-op success and `cancel` stays safe to call from another
//! thread without touching freed memory.

use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use shinki_emu_abi as abi;
use shinki_emu_sdk::native::NativeFailure;
use shinki_emu_sdk::runtime as runtime;

use crate::config::GlobalConfig;
use crate::discovery::{
    BootConfig, BootFailure, discover_boot_script_with, discover_engine,
    resolve_script_profile,
};
use crate::family;
use crate::profile::ResourceIndex;
use crate::session::{MAX_INPUT_EVENTS, Session, resource_root};

/// Longest UTF-8 path accepted from the host.
const PATH_LIMIT: usize = 32_768;

// Probe game IDs stay reachable until the next ordinary module call.
thread_local! {
    static PROBE_GAME_ID: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

static API: abi::CoreApi = abi::CoreApi {
    header: abi::Header::of::<abi::CoreApi>(),
    layout: abi::CORE_LAYOUT,
    describe: Some(describe),
    open: Some(open),
    input: Some(input),
    state: Some(state),
    cancel: Some(cancel),
    close: Some(close),
    extension: Some(shinki_emu_sdk::vfs_extension!(crate::profile::vfs::mount, extension, mount_tree)),
};

static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);
static SESSIONS: OnceLock<Mutex<HashMap<usize, Arc<Session>>>> = OnceLock::new();

fn sessions() -> MutexGuard<'static, HashMap<usize, Arc<Session>>> {
    SESSIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Query entry for the dynamically loaded core package.
///
/// # Safety
/// A non-null `output` must be writable for one table pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn shinki_emu_query(
    version: u32,
    output: *mut *const abi::CoreApi,
) -> abi::Status {
    if output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null()) };
    if version != abi::ABI_VERSION {
        return abi::UNSUPPORTED;
    }
    unsafe { output.write(&API) };
    abi::OK
}

fn invalid(code: &'static str, message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::INVALID_ARGUMENT, code, message)
}

fn boundary(
    error: *mut abi::Error,
    run: impl FnOnce() -> Result<(), NativeFailure>,
) -> abi::Status {
    let result = catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        Err(NativeFailure::new(
            abi::PANICKED,
            "LUCA_PANICKED",
            "LUCA callback panicked",
        ))
    });
    let (status, diagnostic) = match result {
        Ok(()) => (abi::OK, abi::Error::default()),
        Err(cause) if cause.status == abi::NO_MATCH => (abi::NO_MATCH, abi::Error::default()),
        Err(cause) => (cause.status, cause.diagnostic()),
    };
    if !error.is_null() {
        unsafe { error.write(diagnostic) };
    }
    status
}

struct DescriptorStorage {
    descriptor: abi::Descriptor,
}
// SAFETY: the storage is built once from immutable library-lifetime tables.
unsafe impl Send for DescriptorStorage {}
// SAFETY: see the `Send` implementation; readers only copy the immutable value.
unsafe impl Sync for DescriptorStorage {}

static DESCRIPTOR: OnceLock<DescriptorStorage> = OnceLock::new();

fn descriptor_storage() -> &'static DescriptorStorage {
    DESCRIPTOR.get_or_init(|| DescriptorStorage {
        descriptor: build_descriptor(),
    })
}

fn leak_bytes(text: &str) -> abi::Bytes {
    if text.is_empty() {
        return abi::Bytes::EMPTY;
    }
    let leaked: &'static [u8] = Box::leak(text.as_bytes().to_vec().into_boxed_slice());
    abi::Bytes::from_static(leaked)
}

fn config_default(value: &runtime::ConfigValue) -> abi::ConfigValue {
    let mut output = abi::ConfigValue {
        kind: 0,
        reserved: 0,
        integer: 0,
        number: 0.0,
        text: abi::Bytes::EMPTY,
    };
    match value {
        runtime::ConfigValue::Bool(flag) => {
            output.kind = abi::VALUE_BOOL;
            output.integer = i64::from(*flag);
        }
        runtime::ConfigValue::Integer(integer) => {
            output.kind = abi::VALUE_INTEGER;
            output.integer = *integer;
        }
        runtime::ConfigValue::Number(number) => {
            output.kind = abi::VALUE_NUMBER;
            output.number = *number;
        }
        runtime::ConfigValue::String(text) | runtime::ConfigValue::Enum(text) => {
            output.kind = if matches!(value, runtime::ConfigValue::String(_)) {
                abi::VALUE_STRING
            } else {
                abi::VALUE_ENUM
            };
            output.text = leak_bytes(text);
        }
    }
    output
}

fn config_field(field: &runtime::ConfigField) -> abi::ConfigField {
    let mut output = abi::ConfigField {
        id: leak_bytes(&field.id),
        label: leak_bytes(&field.label),
        group: leak_bytes(&field.group),
        default_value: config_default(&field.default),
        integer_min: 0,
        integer_max: 0,
        number_min: 0.0,
        number_max: 0.0,
        max_bytes: 0,
        flags: 0,
        choices: ptr::null(),
        choice_count: 0,
        description: abi::Bytes::EMPTY,
        choice_labels: ptr::null(),
        step: 0.0,
        unit: abi::Bytes::EMPTY,
    };
    match &field.kind {
        runtime::ConfigKind::Bool => {}
        runtime::ConfigKind::Integer { min, max } => {
            output.integer_min = *min;
            output.integer_max = *max;
        }
        runtime::ConfigKind::Number { min, max } => {
            output.number_min = *min;
            output.number_max = *max;
        }
        runtime::ConfigKind::String { max_bytes } => {
            output.max_bytes = *max_bytes;
            if matches!(field.id.as_str(), family::SCRIPT_ROOT | family::SAVE_ROOT) {
                output.flags = abi::CONFIG_FLAG_DIRECTORY_PATH | abi::CONFIG_FLAG_GAME_RELATIVE;
            }
        }
        runtime::ConfigKind::Enum { choices } => {
            let leaked: &'static [abi::Bytes] = Box::leak(
                choices
                    .iter()
                    .map(|choice| leak_bytes(choice))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            output.choices = leaked.as_ptr();
            output.choice_count = leaked.len();
            // The runtime schema carries no separate labels; the choice text
            // is a valid user-visible label for the ABI validator.
            output.choice_labels = leaked.as_ptr();
        }
    }
    output
}

fn build_descriptor() -> abi::Descriptor {
    let descriptor = family::descriptor();
    let formats: &'static [abi::Bytes] = Box::leak(
        descriptor
            .supported_formats
            .iter()
            .map(|format| leak_bytes(format))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let configuration: &'static [abi::ConfigField] = Box::leak(
        descriptor
            .configuration
            .iter()
            .map(config_field)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    abi::Descriptor {
        header: abi::Header::of::<abi::Descriptor>(),
        family_id: leak_bytes(&descriptor.family_id),
        plugin_id: leak_bytes(&descriptor.plugin_id),
        version: leak_bytes(&descriptor.version),
        behavior: Some(abi::behaviors!(
            abi::CAP_CPU_SURFACE => 1,
            abi::CAP_RENDER_EXTENT => 1,
        )),
        formats: formats.as_ptr(),
        format_count: formats.len(),
        configuration: configuration.as_ptr(),
        configuration_count: configuration.len(),
        display_name: abi::Bytes::from_static(b"LUCA System"),
        family_name: abi::Bytes::from_static(b"LUCA System"),
        render: abi::RenderExtentSupport {
            min: abi::Extent { width: 320, height: 180 },
            max: abi::Extent { width: 3840, height: 2160 },
            default: abi::Extent { width: 1920, height: 1080 },
            flags: 0,
            reserved: 0,
        },
    }
}

unsafe extern "C" fn initialize(
    diagnostics: *const abi::Diagnostics,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        let sink = unsafe { diagnostics.as_ref() }.ok_or_else(|| {
            invalid("LUCA_DIAGNOSTICS", "diagnostics sink is required")
        })?;
        if !sink.header.accepts::<abi::Diagnostics>()
            || sink.emit.is_none()
            || sink.flush.is_none()
        {
            return Err(invalid(
                "LUCA_DIAGNOSTICS",
                "diagnostics sink is malformed",
            ));
        }
        unsafe { abi::diagnostic_bridge::install(*sink) }.map_err(|status| {
            NativeFailure::new(
                status,
                "LUCA_DIAGNOSTICS",
                "diagnostics sink could not be installed",
            )
        })
    })
}

unsafe extern "C" fn describe(
    output: *mut abi::Descriptor,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if output.is_null() {
            return Err(invalid("LUCA_REQUEST", "descriptor output is required"));
        }
        unsafe { output.write(descriptor_storage().descriptor) };
        Ok(())
    })
}

unsafe extern "C" fn probe(
    path: abi::Bytes,
    output: *mut abi::ProbeResult,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if output.is_null() {
            return Err(invalid("LUCA_REQUEST", "probe output is required"));
        }
        let path = Path::new(
            unsafe { path.text(PATH_LIMIT) }
                .map_err(|_| invalid("LUCA_REQUEST", "probe path is not valid UTF-8"))?,
        );
        let Some(report) = family::probe(path).map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_PROBE",
                "game directory could not be probed",
            )
        })?
        else {
            return Err(NativeFailure::new(abi::NO_MATCH, "", ""));
        };
        let game_id = PROBE_GAME_ID.with(|storage| {
            let mut id = storage.borrow_mut();
            *id = report.game_id;
            abi::Bytes::new(id.as_bytes())
        });
        unsafe {
            output.write(abi::ProbeResult {
                game_id,
                format: abi::Bytes::from_static(family::FORMAT.as_bytes()),
                confidence_permyriad: report.confidence_permyriad,
                reserved: 0,
            });
        }
        Ok(())
    })
}

fn audio_device_from_config(config: &[runtime::ConfigEntry]) -> crate::audio::output::AudioDevice {
    config
        .iter()
        .find(|entry| entry.id == family::HEADLESS_AUDIO_DEVICE)
        .and_then(|entry| match &entry.value {
            runtime::ConfigValue::Enum(name) => {
                crate::audio::output::AudioDevice::from_name(name)
            }
            _ => None,
        })
        .unwrap_or(crate::audio::output::AudioDevice::Native)
}

fn config_bool(config:&[runtime::ConfigEntry],id:&str)->Option<bool>{
    config.iter().find(|field|field.id==id).and_then(|entry|match &entry.value{
        runtime::ConfigValue::Bool(value)=>Some(*value),
        _=>None
    })
}

fn config_string<'a>(config: &'a [runtime::ConfigEntry], id: &str) -> Option<&'a str> {
    config
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| match &entry.value {
            runtime::ConfigValue::String(text) => Some(text.as_str()),
            _ => None,
        })
}

struct HostDirectories {
    cache: Option<PathBuf>,
    data: Option<PathBuf>,
}

/// Copy the optional host directories out of the borrowed service storage.
fn host_directories(request: &abi::OpenRequest) -> Result<HostDirectories, NativeFailure> {
    let directories = unsafe {
        request.service::<abi::HostDirectoriesV1>(abi::DIRECTORIES_SERVICE, 1)
    }
    .map_err(|_| invalid("LUCA_REQUEST", "open request is malformed"))?;
    let Some(directories) = directories else {
        return Ok(HostDirectories {
            cache: None,
            data: cfg!(target_os="emscripten").then(|| PathBuf::from("/user")),
        });
    };
    let directories = unsafe { *directories };
    Ok(HostDirectories {
        cache: host_directory(directories.cache_directory)?,
        data: host_directory(directories.data_directory)?,
    })
}

fn host_directory(bytes: abi::Bytes) -> Result<Option<PathBuf>, NativeFailure> {
    let text = unsafe { bytes.text(abi::MAX_HOST_DIRECTORY_BYTES) }
        .map_err(|_| invalid("LUCA_REQUEST", "host directory is not valid UTF-8"))?;
    if text.is_empty() {
        return Ok(None);
    }
    if text.contains('\0') {
        return Err(invalid("LUCA_REQUEST", "host directory contains a NUL byte"));
    }
    let path = Path::new(text);
    if !path.is_absolute() {
        return Err(invalid("LUCA_REQUEST", "host directory must be absolute"));
    }
    Ok(Some(path.to_path_buf()))
}

fn check_cancelled(
    service: abi::CancellationService,
    session_epoch: u64,
) -> Result<(), NativeFailure> {
    let cancelled = service
        .is_cancelled
        .is_some_and(|check| (unsafe { check(service.context, session_epoch) }) != 0);
    if cancelled {
        Err(NativeFailure::new(
            abi::CANCELLED,
            "LUCA_CANCELLED",
            "open was cancelled",
        ))
    } else {
        Ok(())
    }
}

unsafe extern "C" fn open(
    request: *const abi::OpenRequest,
    output: *mut abi::OpenResult,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if output.is_null() {
            return Err(invalid("LUCA_REQUEST", "open output is required"));
        }
        // A failed open must never leave an owned handle behind.
        unsafe { (&raw mut (*output).session).write(ptr::null_mut()) };
        let request = unsafe { request.as_ref() }
            .ok_or_else(|| invalid("LUCA_REQUEST", "open request is required"))?;
        if !request.header.accepts::<abi::OpenRequest>()
            || !request.host.header.accepts::<abi::HostServices>()
            || request.host.cancellation.is_cancelled.is_none()
            || request.session_epoch == 0
        {
            return Err(invalid("LUCA_REQUEST", "open request is malformed"));
        }
        check_cancelled(request.host.cancellation, request.session_epoch)?;
        let host = host_directories(request)?;

        let descriptor = descriptor_storage().descriptor;
        // The descriptor and behavior query live in this module for its lifetime.
        let supports_extent = unsafe { descriptor.supports(abi::CAP_RENDER_EXTENT, 1) }
            .map_err(|_| invalid("LUCA_REQUEST", "render behavior is invalid"))?;
        descriptor
            .render
            .validate_request(supports_extent, request.render_extent)
            .map_err(|_| invalid("LUCA_REQUEST", "render extent is not supported"))?;
        let requested_extent = request.render_extent;
        let entries = unsafe { shinki_emu_sdk::native::config_entries(descriptor, request) }
            .map_err(|_| invalid("LUCA_CONFIG", "configuration is invalid"))?;
        let fields = family::config_fields();
        let resolved = shinki_emu_sdk::runtime::resolve_config(&fields, &entries)
            .map_err(|_| invalid("LUCA_CONFIG", "configuration is invalid"))?;
        let audio_device = audio_device_from_config(&resolved);

        let game_path = unsafe { request.game_path.text(PATH_LIMIT) }
            .map_err(|_| invalid("LUCA_REQUEST", "game path is not valid UTF-8"))?;
        if game_path.is_empty() {
            return Err(invalid("LUCA_REQUEST", "game path is empty"));
        }
        check_cancelled(request.host.cancellation, request.session_epoch)?;
        let probe = family::probe(Path::new(game_path)).map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_PROBE",
                "game directory could not be probed",
            )
        })?;
        let Some(probe) = probe else {
            return Err(NativeFailure::new(abi::NO_MATCH, "", ""));
        };
        let save_root = config_string(&resolved, family::SAVE_ROOT).unwrap_or("");
        let directories = crate::save::resolve_directories(
            save_root,
            Path::new(game_path),
            &probe.game_id,
            host.cache,
            host.data,
        )
        .map_err(|_| invalid("LUCA_DIRECTORY", "save directory is invalid"))?;
        let script_root = config_string(&resolved, family::SCRIPT_ROOT).unwrap_or("");
        let resource_root = resource_root(script_root, Path::new(game_path));
        let engine_image = discover_engine(Path::new(game_path));
        let executable_directory = engine_image
            .as_ref()
            .and_then(|(path, _, _)| path.parent().map(Path::to_path_buf));
        let resources = match engine_image.as_ref() {
            Some((_, image, _)) => ResourceIndex::open_with_exe(&resource_root, image).ok(),
            None => ResourceIndex::open(&resource_root).ok(),
        }
        .map(|index| Arc::new(Mutex::new(index)));
        let engine = engine_image.map(|(_, _, profile)| profile);
        check_cancelled(request.host.cancellation, request.session_epoch)?;
        let profile = resolve_script_profile(engine.as_ref(), &resource_root);
        let discovery = discover_boot_script_with(
            &resource_root,
            &profile,
            engine.as_ref(),
            &BootConfig::default(),
        );
        check_cancelled(request.host.cancellation, request.session_epoch)?;

        let session = Arc::new({
            let session = Session::with_audio_device(request.session_epoch, audio_device)
                .with_directories(directories)
                .with_game_root(PathBuf::from(game_path));
            match executable_directory {
                Some(directory) => session.with_executable_directory(directory),
                None => session,
            }
        });
        let system_scan = crate::param::scan_system_files(Path::new(game_path)).ok();
        let config = resources.as_ref().map(|resources| {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut config = GlobalConfig::engine_defaults(engine.as_ref(), &index);
            if let Some(scan) = system_scan.as_ref() {
                let _ = config.apply_system_scan(scan);
                if let Some(variant) = engine
                    .as_ref()
                    .and_then(|engine| engine.native_save_variant())
                {
                    let _ = config.apply_native_engine_fields(scan, variant);
                }
            }
            if requested_extent != abi::Extent::default() {
                config.screen.frame_width = Some(requested_extent.width);
                config.screen.frame_height = Some(requested_extent.height);
            }
            config.font_fallback=config_bool(&resolved,family::FONT_FALLBACK).unwrap_or(true);
            config.skip_movies=config_bool(&resolved,family::SKIP_MOVIE).unwrap_or(false);
            config
        });
        // Scanning for defaults does not grant a write target in the
        // game directory. Confirmed changes go to the host save root.
        match (discovery.script, resources) {
            (Some(boot), Some(resources)) => {
                session.attach_boot_script_with_config(
                    resources,
                    boot,
                    profile,
                    engine.as_ref(),
                    config,
                );
            }
            (Some(_), None) => {
                return Err(NativeFailure::new(abi::CORE_ERROR,"LUCA_RESOURCES",
                    BootFailure::ResourcesUnavailable.code()));
            }
            (None, _) => {
                return Err(NativeFailure::new(abi::CORE_ERROR,"LUCA_BOOT",
                    discovery.failure.unwrap_or(BootFailure::NoDecodableEntry).code()));
            }
        }
        let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            return Err(NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_HANDLE",
                "session handle space exhausted",
            ));
        }
        sessions().insert(id, Arc::clone(&session));
        let handle = ptr::without_provenance_mut::<c_void>(id);
        unsafe {
            output.write(abi::OpenResult {
                session: handle,
                context_epoch: session.context_epoch(),
                output_epoch: session.output_epoch(),
                surface: session.surface(),
            });
        }
        Ok(())
    })
}

fn session_handle(handle: abi::Session) -> Option<(usize, Arc<Session>)> {
    if handle.is_null() {
        return None;
    }
    let id = handle.addr();
    sessions().get(&id).map(|session| (id, Arc::clone(session)))
}

fn live_session(handle: abi::Session) -> Result<Arc<Session>, NativeFailure> {
    session_handle(handle)
        .map(|(_, session)| session)
        .ok_or_else(|| invalid("LUCA_REQUEST", "session handle is required"))
}

unsafe extern "C" fn input(
    handle: abi::Session,
    events: *const abi::InputEvent,
    count: usize,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        let session = live_session(handle)?;
        let events = unsafe { abi::borrowed_array(events, count, MAX_INPUT_EVENTS) }
            .map_err(|_| invalid("LUCA_REQUEST", "input events are malformed"))?;
        session.input(events)
    })
}

unsafe extern "C" fn control(
    handle: abi::Session,
    command: u32,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || live_session(handle)?.control(command))
}

unsafe extern "C" fn state(
    handle: abi::Session,
    output: *mut abi::SessionState,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if output.is_null() {
            return Err(invalid("LUCA_REQUEST", "state output is required"));
        }
        let session = live_session(handle)?;
        unsafe { output.write(session.state()) };
        Ok(())
    })
}

unsafe extern "C" fn frame(
    handle: abi::Session,
    previous: abi::FrameIdentity,
    output: *mut abi::FrameSurface,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if output.is_null() {
            return Err(invalid("LUCA_REQUEST", "frame output is required"));
        }
        let session = live_session(handle)?;
        let surface = session.frame(previous)?;
        unsafe { output.write(surface) };
        Ok(())
    })
}

unsafe extern "C" fn cancel(session: abi::Session) {
    if let Some((_, session)) = session_handle(session) {
        session.cancel();
    }
}

unsafe extern "C" fn close(session: abi::Session, error: *mut abi::Error) -> abi::Status {
    boundary(error, || {
        if session.is_null() {
            return Err(invalid("LUCA_REQUEST", "session handle is required"));
        }
        // Removing the entry consumes the handle; a repeated close is a no-op.
        if let Some(session) = sessions().remove(&session.addr()) {
            session.close().map_err(|_| {
                NativeFailure::new(
                    abi::CORE_ERROR,
                    "LUCA_AUDIO",
                    "audio output could not be drained",
                )
            })?;
        }
        Ok(())
    })
}

unsafe extern "C" fn dynamic_render_extent(
    session: abi::Session,
    extent: abi::Extent,
) -> abi::Status {
    if session.is_null() || extent.width == 0 || extent.height == 0 {
        return abi::INVALID_ARGUMENT;
    }
    let Some((_, session)) = session_handle(session) else {
        return abi::INVALID_ARGUMENT;
    };
    match session.request_render_extent(extent.width, extent.height) {
        Ok(()) => abi::OK,
        Err(failure) => failure.status,
    }
}

static DYNAMIC_RENDER_EXTENT: abi::DynamicRenderExtentV1 = abi::DynamicRenderExtentV1 {
    header: abi::DynamicRenderExtentV1::HEADER,
    request: Some(dynamic_render_extent),
};

unsafe extern "C" fn dispatch_routed(
    handle: abi::Session,
    event: *const abi::RoutedInput,
    handled: *mut u32,
    error: *mut abi::Error,
) -> abi::Status {
    boundary(error, || {
        if handled.is_null() || !handled.is_aligned() {
            return Err(invalid("LUCA_REQUEST", "input result is required"));
        }
        unsafe { handled.write(0) };
        if event.is_null() || !event.is_aligned() {
            return Err(invalid("LUCA_REQUEST", "routed input is required"));
        }
        let accepted = live_session(handle)?.routed_input(unsafe { event.read() })?;
        unsafe { handled.write(u32::from(accepted)) };
        Ok(())
    })
}

static INPUT_PROFILE: abi::InputV1 = abi::InputV1 {
    header: abi::Header::of::<abi::InputV1>(),
    mode: abi::INPUT_CONTACT,
    flags: abi::PREFER_TOUCH | abi::HANDLE_BACK,
    tap: 0,
    swipe_up: 0,
    dispatch: Some(dispatch_routed),
};
static POINTER_CANCEL: abi::Header = abi::Header::of::<abi::Header>();
// The gamepad v1 marker has an explicit endpoint version. The other two
// tables above carry the base ABI version inside the returned header.
static GAMEPAD: abi::Header = abi::Header { version: 1, ..abi::Header::of::<abi::Header>() };

unsafe extern "C" fn extension(
    name: abi::Bytes,
    version: u32,
    output: *mut *const c_void,
) -> abi::Status {
    if output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null()) };
    const STANDARD: abi::StandardExtensions = abi::standard_extensions!(
        Some(initialize),
        Some(probe),
        Some(control),
        Some(frame)
    );
    let selector = unsafe { name.as_slice(128) }.unwrap_or_default();
    #[cfg(target_os="emscripten")]
    if selector == b"shinki.emu.cooperative_pump" && version == 1 {
        static WEB: abi::CooperativePumpV1 = abi::CooperativePumpV1 {
            header: abi::CooperativePumpV1::HEADER, advance: Some(web_tick),
        };
        unsafe { output.write(ptr::from_ref(&WEB).cast()) };
        return abi::OK;
    }
    if selector == abi::INPUT_EXTENSION && version == abi::INPUT_VERSION {
        unsafe { output.write(ptr::from_ref(&INPUT_PROFILE).cast()) };
        return abi::OK;
    }
    if selector == abi::INPUT_POINTER_CANCEL_EXTENSION && version == abi::INPUT_POINTER_CANCEL_VERSION {
        unsafe { output.write(ptr::from_ref(&POINTER_CANCEL).cast()) };
        return abi::OK;
    }
    if selector == b"shinki.emu.gamepad" && version == GAMEPAD.version {
        unsafe { output.write(ptr::from_ref(&GAMEPAD).cast()) };
        return abi::OK;
    }
    if selector == abi::DYNAMIC_RENDER_EXTENT_EXTENSION
        && version == abi::DynamicRenderExtentV1::HEADER.version
    {
        let table: *const c_void = (&DYNAMIC_RENDER_EXTENT
            as *const abi::DynamicRenderExtentV1)
            .cast();
        unsafe { output.write(table) };
        return abi::OK;
    }
    if let Some(table) = STANDARD.resolve(selector, version) {
        unsafe { output.write(table) };
        return abi::OK;
    }
    abi::UNSUPPORTED
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    unsafe extern "C" fn cancellation_check(context: *mut c_void, _epoch: u64) -> u32 {
        if context.is_null() {
            return 0;
        }
        u32::from(unsafe { &*context.cast::<AtomicBool>() }.load(Ordering::Acquire))
    }

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "luca-native-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("files").join("script")).expect("temp root");
            let pak = build_pak(&PakPlan {
                flags: 0x080b_0601,
                block_size: 256,
                id_start: 0,
                subdir: Some("script".to_string()),
                entries: vec![PakEntry::new("entry0".to_string(),
                    crate::fixtures::script(&[crate::fixtures::Instr::new(25,0,vec![])]))],
            });
            fs::write(path.join("files").join("script").join("SCRIPT.PAK"), pak)
                .expect("temp package");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn host_services(cancelled: &AtomicBool) -> abi::HostServices {
        abi::HostServices {
            header: abi::Header::of::<abi::HostServices>(),
            text: abi::TextService {
                context: ptr::null_mut(),
                request: None,
                acknowledge: None,
                invalidate: None,
            },
            window: abi::WindowService {
                context: ptr::null_mut(),
                request: None,
                invalidate: None,
            },
            cancellation: abi::CancellationService {
                context: ptr::from_ref(cancelled).cast_mut().cast(),
                is_cancelled: Some(cancellation_check),
            },
        }
    }

    const NULL_DEVICE:abi::ConfigEntry=abi::ConfigEntry{
        id:abi::Bytes::from_static(b"headless_audio_device"),
        value:abi::ConfigValue{
            kind:abi::VALUE_ENUM,reserved:0,integer:0,number:0.,
            text:abi::Bytes::from_static(b"nullaudiodevice"),
        }
    };

    fn request(path: &Path, cancelled: &AtomicBool) -> abi::OpenRequest {
        let fields:&'static [abi::ConfigEntry]=&[NULL_DEVICE];
        abi::OpenRequest {
            header: abi::Header::of::<abi::OpenRequest>(),
            game_path: abi::Bytes::new(path.to_str().expect("utf-8 path").as_bytes()),
            session_epoch: 7,
            configuration: fields.as_ptr(),
            configuration_count: fields.len(),
            window: abi::WindowState {
                drawable_width: 1920,
                drawable_height: 1080,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
            host: host_services(cancelled),
            module_owner: ptr::null_mut(),
            render_extent: abi::Extent::default(),
            services: ptr::null(),
            service_count: 0,
        }
    }

    fn open_request(
        request: &abi::OpenRequest,
    ) -> (abi::Status, abi::OpenResult, abi::Error) {
        let mut output: abi::OpenResult = unsafe { std::mem::zeroed() };
        let mut error = abi::Error::default();
        let status = unsafe {
            open(
                ptr::from_ref(request),
                ptr::from_mut(&mut output),
                &mut error,
            )
        };
        (status, output, error)
    }

    /// The core package re-exports this symbol, so the query must hand out a
    /// v4 layout table, advertise the standard extension tables, and reject
    /// other ABI versions or unknown extensions without a stale pointer.
    #[test]
    fn core_reports_v4_abi_and_standard_extensions_validate() {
        assert_eq!(abi::ABI_VERSION, 4);
        assert_eq!(API.header.version, abi::ABI_VERSION);
        assert_eq!(API.layout, abi::CORE_LAYOUT);
        API.validate().expect("static ABI table validates");

        let mut table: *const abi::CoreApi = ptr::null();
        assert_eq!(
            unsafe { shinki_emu_query(abi::ABI_VERSION, &mut table) },
            abi::OK
        );
        assert!(!table.is_null());
        let api = unsafe { &*table };
        api.validate().expect("query table must be complete");
        assert_eq!(api.header.version, abi::ABI_VERSION);
        assert_eq!(api.layout, abi::CORE_LAYOUT);
        let queried = unsafe { abi::query_core(shinki_emu_query) }.expect("v4 query validates");
        assert_eq!(queried.layout, abi::CORE_LAYOUT);

        for version in [abi::ABI_VERSION - 1, abi::ABI_VERSION + 1] {
            let mut rejected: *const abi::CoreApi = ptr::dangling();
            assert_eq!(
                unsafe { shinki_emu_query(version, &mut rejected) },
                abi::UNSUPPORTED
            );
            assert!(rejected.is_null());
        }
        assert_eq!(
            unsafe { shinki_emu_query(abi::ABI_VERSION, ptr::null_mut()) },
            abi::INVALID_ARGUMENT
        );

        assert!(unsafe { api.table::<abi::VfsV1>(abi::VFS_EXTENSION, abi::VfsV1::HEADER) }
            .unwrap().unwrap().valid());
        let lookup = api.extension.expect("extension dispatch is exported");

        let mut raw: *const c_void = ptr::dangling();
        for (name, expected) in [
            (abi::INPUT_EXTENSION, abi::Header::of::<abi::InputV1>()),
            (abi::INPUT_POINTER_CANCEL_EXTENSION, abi::Header::of::<abi::Header>()),
            (&b"shinki.emu.gamepad"[..], GAMEPAD),
        ] {
            assert_eq!(unsafe { lookup(abi::Bytes::new(name), 1, &mut raw) }, abi::OK);
            assert!(!raw.is_null());
            let header = unsafe { *raw.cast::<abi::Header>() };
            assert_eq!((header.version, header.size), (expected.version, expected.size));
            if name == abi::INPUT_EXTENSION {
                let table = unsafe { *raw.cast::<abi::InputV1>() };
                assert!(table.valid());
                assert_eq!(table.mode, abi::INPUT_CONTACT);
                assert_eq!(table.flags, abi::PREFER_TOUCH | abi::HANDLE_BACK);
                let mut handled = 1;
                assert_eq!(unsafe {
                    table.dispatch.unwrap()(ptr::null_mut(), ptr::null(), &mut handled, ptr::null_mut())
                }, abi::INVALID_ARGUMENT);
                assert_eq!(handled, 0);
            }
            assert_eq!(unsafe {lookup(abi::Bytes::new(name), 2, &mut raw)}, abi::UNSUPPORTED);
            assert!(raw.is_null());
        }
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::DIAGNOSTICS_EXTENSION), 1, &mut raw) },
            abi::OK
        );
        assert!(!raw.is_null());
        let diagnostics = unsafe { &*raw.cast::<abi::DiagnosticsSinkV1>() };
        assert_eq!(diagnostics.header.version, 1);
        assert_eq!(diagnostics.header.size, abi::DiagnosticsSinkV1::HEADER.size);
        assert!(diagnostics.initialize.is_some());
        assert!(
            unsafe {
                api.table::<abi::DiagnosticsSinkV1>(
                    abi::DIAGNOSTICS_EXTENSION,
                    abi::DiagnosticsSinkV1::HEADER,
                )
            }
            .expect("diagnostics table validates")
            .is_some()
        );

        let descriptor = &descriptor_storage().descriptor;
        assert_eq!(unsafe { descriptor.supports(abi::CAP_CPU_SURFACE, 1) }, Ok(true));
        let extent = unsafe { descriptor.supports(abi::CAP_RENDER_EXTENT, 1) }.unwrap();
        assert!(extent);
        descriptor
            .render
            .validate(extent)
            .expect("render extent support validates");
        descriptor
            .render
            .validate_request(extent, abi::Extent { width: 3840, height: 2160 })
            .expect("4k extent accepted");
        assert!(
            descriptor
                .render
                .validate_request(extent, abi::Extent { width: 3841, height: 2160 })
                .is_err()
        );
        let mut extent_raw: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe {
                lookup(
                    abi::Bytes::new(abi::DYNAMIC_RENDER_EXTENT_EXTENSION),
                    abi::DynamicRenderExtentV1::HEADER.version,
                    &mut extent_raw,
                )
            },
            abi::OK
        );
        assert!(!extent_raw.is_null());
        let extent_table = unsafe { &*extent_raw.cast::<abi::DynamicRenderExtentV1>() };
        assert_eq!(extent_table.header.size, abi::DynamicRenderExtentV1::HEADER.size);
        assert!(extent_table.request.is_some());
        let mut rejected_extent: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe {
                lookup(
                    abi::Bytes::new(abi::DYNAMIC_RENDER_EXTENT_EXTENSION),
                    abi::DynamicRenderExtentV1::HEADER.version + 1,
                    &mut rejected_extent,
                )
            },
            abi::UNSUPPORTED
        );
        assert!(rejected_extent.is_null());

        let mut raw: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::PROBE_EXTENSION), 1, &mut raw) },
            abi::OK
        );
        assert!(!raw.is_null());
        let probe = unsafe { &*raw.cast::<abi::ProbeV1>() };
        assert_eq!(probe.header.version, 1);
        assert_eq!(probe.header.size, abi::ProbeV1::HEADER.size);
        assert!(probe.probe.is_some());
        assert!(
            unsafe { api.table::<abi::ProbeV1>(abi::PROBE_EXTENSION, abi::ProbeV1::HEADER) }
                .expect("probe table validates")
                .is_some()
        );

        let mut raw: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::SESSION_CONTROL_EXTENSION), 1, &mut raw) },
            abi::OK
        );
        assert!(!raw.is_null());
        let control = unsafe { &*raw.cast::<abi::SessionControlV1>() };
        assert_eq!(control.header.version, 1);
        assert_eq!(control.header.size, abi::SessionControlV1::HEADER.size);
        assert!(control.control.is_some());
        assert!(
            unsafe {
                api.table::<abi::SessionControlV1>(
                    abi::SESSION_CONTROL_EXTENSION,
                    abi::SessionControlV1::HEADER,
                )
            }
            .expect("control table validates")
            .is_some()
        );

        let mut raw: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::CPU_FRAME_EXTENSION), 1, &mut raw) },
            abi::OK
        );
        assert!(!raw.is_null());
        let frame = unsafe { &*raw.cast::<abi::CpuFrameV1>() };
        assert_eq!(frame.header.version, 1);
        assert_eq!(frame.header.size, abi::CpuFrameV1::HEADER.size);
        assert!(frame.frame.is_some());
        assert!(
            unsafe { api.table::<abi::CpuFrameV1>(abi::CPU_FRAME_EXTENSION, abi::CpuFrameV1::HEADER) }
                .expect("frame table validates")
                .is_some()
        );

        let mut rejected: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe { lookup(abi::Bytes::from_static(b"shinki.emu.unknown"), 1, &mut rejected) },
            abi::UNSUPPORTED
        );
        assert!(rejected.is_null());
        let mut rejected: *const c_void = ptr::dangling();
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::PROBE_EXTENSION), 2, &mut rejected) },
            abi::UNSUPPORTED
        );
        assert!(rejected.is_null());
        assert_eq!(
            unsafe { lookup(abi::Bytes::new(abi::PROBE_EXTENSION), 1, ptr::null_mut()) },
            abi::INVALID_ARGUMENT
        );
    }

    #[test]
    fn describe_matches_family_descriptor() {
        let mut descriptor: abi::Descriptor = unsafe { std::mem::zeroed() };
        let mut error = abi::Error::default();
        assert_eq!(
            unsafe { describe(ptr::from_mut(&mut descriptor), &mut error) },
            abi::OK
        );
        unsafe { descriptor.validate() }.expect("ABI descriptor validates");
        assert_eq!(
            unsafe { descriptor.family_id.text(64) },
            Ok("luca-system")
        );
        assert_eq!(
            unsafe { descriptor.plugin_id.text(64) },
            Ok("shinki.emu.luca")
        );
        assert_eq!(descriptor.format_count, 1);
        assert_eq!(descriptor.configuration_count, 5);
        let formats = unsafe { abi::borrowed_array(descriptor.formats, 1, 8) }
            .expect("formats readable");
        assert_eq!(unsafe { formats[0].text(64) }, Ok("luca-system.pak"));
        let fields = unsafe {
            abi::borrowed_array(
                descriptor.configuration,
                descriptor.configuration_count,
                abi::MAX_CONFIG_FIELDS,
            )
        }
        .expect("configuration readable");
        unsafe { abi::validate_config(fields, &[]) }.expect("empty config is valid");
    }

    #[test]
    fn invalid_script_package_never_publishes_a_session() {
        let root=TempRoot::new("invalid-script");
        let path=root.path().join("files").join("script").join("SCRIPT.PAK");
        let invalid=build_pak(&PakPlan{
            flags:0x080b_0601,block_size:256,id_start:0,subdir:Some("script".to_string()),
            entries:vec![PakEntry::new("entry0".to_string(),vec![1,2,3,4])],
        });
        fs::write(path,invalid).unwrap();
        let cancelled=AtomicBool::new(false);
        let req=request(root.path(),&cancelled);
        let (status,output,error)=open_request(&req);
        assert_eq!(status,abi::CORE_ERROR);
        assert!(output.session.is_null());
        assert_eq!(&error.code[..error.code_len as usize],b"LUCA_BOOT");
    }

    #[test]
    fn open_rejects_invalid_config() {
        let root = TempRoot::new("config");
        let cancelled = AtomicBool::new(false);
        let base = request(root.path(), &cancelled);

        let unknown = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"unknown"),
            value: abi::ConfigValue {
                kind: abi::VALUE_BOOL,
                reserved: 0,
                integer: 1,
                number: 0.0,
                text: abi::Bytes::EMPTY,
            },
        };
        let wrong_type = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"script_root"),
            value: unknown.value,
        };
        let bad_bool = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"skip_movie"),
            value: abi::ConfigValue {
                kind: abi::VALUE_BOOL,
                reserved: 0,
                integer: 2,
                number: 0.0,
                text: abi::Bytes::EMPTY,
            },
        };
        for entry in [unknown, wrong_type, bad_bool] {
            let mut request = base;
            let fields=[NULL_DEVICE,entry];
            request.configuration = fields.as_ptr();
            request.configuration_count = fields.len();
            let (status, output, error) = open_request(&request);
            assert_eq!(status, abi::INVALID_ARGUMENT);
            assert!(output.session.is_null());
            assert!(error.code_len > 0);
        }
    }

    /// The headless device choice is declared by the descriptor, accepted in
    /// startup configuration, and closes cleanly without starting hardware.
    #[test]
    fn open_accepts_null_audio_device() {
        let root = TempRoot::new("audio");
        let cancelled = AtomicBool::new(false);
        let mut request = request(root.path(), &cancelled);
        let entry = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"headless_audio_device"),
            value: abi::ConfigValue {
                kind: abi::VALUE_ENUM,
                reserved: 0,
                integer: 0,
                number: 0.0,
                text: abi::Bytes::from_static(b"nullaudiodevice"),
            },
        };
        request.configuration = ptr::from_ref(&entry);
        request.configuration_count = 1;
        let (status, output, error) = open_request(&request);
        assert_eq!(
            status,
            abi::OK,
            "{}",
            String::from_utf8_lossy(&error.code[..error.code_len as usize])
        );
        assert!(!output.session.is_null());
        let mut error = abi::Error::default();
        assert_eq!(unsafe { close(output.session, &mut error) }, abi::OK);
    }

    /// Host-supplied cache/data directories are copied while `open` runs and
    /// drive every save write; relative or escaping roots are rejected.
    #[test]
    fn directories_are_copied_before_open_returns() {
        let root = TempRoot::new("directories");
        let cache_dir = TempRoot::new("cache");
        let data_dir = TempRoot::new("data");
        let explicit = TempRoot::new("explicit");
        let cancelled = AtomicBool::new(false);
        let base = request(root.path(), &cancelled);
        let game_id = family::probe(root.path())
            .expect("probe runs")
            .expect("package present")
            .game_id;
        let expected_save = data_dir.path().join("luca").join(&game_id);

        let mut cache_buffer = cache_dir
            .path()
            .to_str()
            .expect("utf-8 cache path")
            .as_bytes()
            .to_vec();
        let mut data_buffer = data_dir
            .path()
            .to_str()
            .expect("utf-8 data path")
            .as_bytes()
            .to_vec();
        let directory_table = abi::HostDirectoriesV1 {
            cache_directory: abi::Bytes::new(cache_buffer.as_slice()),
            data_directory: abi::Bytes::new(data_buffer.as_slice()),
        };
        let service_entries = [abi::ServiceEntry::new(
            abi::DIRECTORIES_SERVICE,
            1,
            &directory_table,
        )];
        let with_directories = abi::OpenRequest {
            services: service_entries.as_ptr(),
            service_count: service_entries.len(),
            ..base
        };
        let mut output: abi::OpenResult = unsafe { std::mem::zeroed() };
        let mut error = abi::Error::default();
        let status = unsafe {
            open(
                ptr::from_ref(&with_directories),
                ptr::from_mut(&mut output),
                &mut error,
            )
        };
        // Overwrite and release the host-owned buffers before touching the session.
        cache_buffer.fill(0);
        data_buffer.fill(0);
        drop(cache_buffer);
        drop(data_buffer);
        assert_eq!(
            status,
            abi::OK,
            "{}",
            String::from_utf8_lossy(&error.code[..error.code_len as usize])
        );
        assert!(!output.session.is_null());

        let (_, session) = session_handle(output.session).expect("session is registered");
        let directories = session.directories().expect("directories are owned");
        assert_eq!(directories.cache_directory.as_deref(), Some(cache_dir.path()));
        assert_eq!(directories.data_directory.as_deref(), Some(data_dir.path()));
        assert_eq!(directories.save_directory, expected_save);
        assert!(directories.save_directory.starts_with(data_dir.path()));

        let mut state = crate::vm::state::State::with_seed(1);
        state.set_int(7, 5);
        let scene = crate::scene::Scene::new();
        let thumbnail = crate::scene::Canvas::new(2, 2).expect("thumbnail canvas");
        let save = crate::save::SaveFile::capture(&state, &scene, thumbnail);
        let path = session.write_save(&save, "slot-1").expect("save writes");
        assert!(path.starts_with(&expected_save));
        assert_eq!(crate::save::SaveFile::read(&path).expect("save reads"), save);

        // A relative host directory is rejected instead of being resolved
        // against the process working directory.
        let relative_table = abi::HostDirectoriesV1 {
            cache_directory: abi::Bytes::from_static(b"relative/cache"),
            data_directory: abi::Bytes::EMPTY,
        };
        let relative_entries = [abi::ServiceEntry::new(
            abi::DIRECTORIES_SERVICE,
            1,
            &relative_table,
        )];
        let relative = abi::OpenRequest {
            services: relative_entries.as_ptr(),
            service_count: relative_entries.len(),
            ..base
        };
        let mut rejected: abi::OpenResult = unsafe { std::mem::zeroed() };
        let mut rejected_error = abi::Error::default();
        let status = unsafe {
            open(
                ptr::from_ref(&relative),
                ptr::from_mut(&mut rejected),
                &mut rejected_error,
            )
        };
        assert_eq!(status, abi::INVALID_ARGUMENT);
        assert!(rejected.session.is_null());

        // An explicit save_root replaces the host data directory; an escaping
        // relative save_root is rejected.
        let entry = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"save_root"),
            value: abi::ConfigValue {
                kind: abi::VALUE_STRING,
                reserved: 0,
                integer: 0,
                number: 0.0,
                text: abi::Bytes::new(
                    explicit.path().to_str().expect("utf-8 path").as_bytes(),
                ),
            },
        };
        let mut configured = base;
        let fields=[NULL_DEVICE,entry];
        configured.configuration = fields.as_ptr();
        configured.configuration_count = fields.len();
        let (status, configured_output, error) = open_request(&configured);
        assert_eq!(
            status,
            abi::OK,
            "{}",
            String::from_utf8_lossy(&error.code[..error.code_len as usize])
        );
        let (_, configured_session) =
            session_handle(configured_output.session).expect("configured session");
        assert_eq!(
            configured_session
                .directories()
                .expect("directories are owned")
                .save_directory,
            explicit.path()
        );
        let mut error = abi::Error::default();
        assert_eq!(
            unsafe { close(configured_output.session, &mut error) },
            abi::OK
        );

        let escape = abi::ConfigEntry {
            id: abi::Bytes::from_static(b"save_root"),
            value: abi::ConfigValue {
                kind: abi::VALUE_STRING,
                reserved: 0,
                integer: 0,
                number: 0.0,
                text: abi::Bytes::from_static(b"../escape"),
            },
        };
        let mut escaping = base;
        let fields=[NULL_DEVICE,escape];
        escaping.configuration = fields.as_ptr();
        escaping.configuration_count = fields.len();
        let (status, escaped, error) = open_request(&escaping);
        assert_eq!(status, abi::INVALID_ARGUMENT);
        assert!(escaped.session.is_null());
        assert!(error.code_len > 0);

        let mut error = abi::Error::default();
        assert_eq!(unsafe { close(output.session, &mut error) }, abi::OK);
    }

    #[test]
    fn cancelled_open_reports_status() {
        let root = TempRoot::new("cancelled");
        let cancelled = AtomicBool::new(true);
        let request = request(root.path(), &cancelled);
        let (status, output, error) = open_request(&request);
        assert_eq!(status, abi::CANCELLED);
        assert!(output.session.is_null());
        assert_eq!(
            &error.code[..error.code_len as usize],
            b"LUCA_CANCELLED"
        );
    }

    #[test]
    fn close_is_idempotent() {
        let root = TempRoot::new("close");
        let cancelled = AtomicBool::new(false);
        let request = request(root.path(), &cancelled);
        let (status, output, _) = open_request(&request);
        assert_eq!(status, abi::OK);
        assert!(!output.session.is_null());
        assert!(output.context_epoch != 0);
        assert!(output.output_epoch != 0);
        output.surface.validate().expect("surface validates");

        let mut error = abi::Error::default();
        assert_eq!(
            unsafe { close(output.session, &mut error) },
            abi::OK
        );
        error = abi::Error::default();
        assert_eq!(
            unsafe { close(output.session, &mut error) },
            abi::OK
        );
        // Cancelling a consumed handle must be inert.
        unsafe { cancel(output.session) };
    }

    #[test]
    fn session_callbacks_drive_pump() {
        let root = TempRoot::new("pump");
        let cancelled = AtomicBool::new(false);
        let request = request(root.path(), &cancelled);
        let (status, output, _) = open_request(&request);
        assert_eq!(status, abi::OK);

        let mut error = abi::Error::default();
        let mut state: abi::SessionState = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { super::state(output.session, &mut state, &mut error) },
            abi::OK
        );
        state.validate().expect("state validates");
        assert_eq!(state.state, abi::SESSION_RUNNING);
        assert_eq!(state.context_epoch, output.context_epoch);
        assert_eq!(state.output_epoch, output.output_epoch);

        let event = abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed: 1,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(b"Enter"),
            logical_key: abi::Bytes::from_static(b"Enter"),
            x: 0.0,
            y: 0.0,
            displayed: abi::FrameIdentity::default(),
            window: abi::WindowState {
                drawable_width: 1920,
                drawable_height: 1080,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
        };
        assert_eq!(
            unsafe { super::input(output.session, &event, 1, &mut error) },
            abi::OK
        );
        assert_eq!(
            unsafe { super::control(output.session, abi::CONTROL_PAUSE, &mut error) },
            abi::OK
        );
        assert_eq!(
            unsafe { super::control(output.session, abi::CONTROL_RESUME, &mut error) },
            abi::OK
        );

        let mut surface: abi::FrameSurface = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                super::frame(
                    output.session,
                    abi::FrameIdentity::default(),
                    &mut surface,
                    &mut error,
                )
            },
            abi::OK
        );
        assert_eq!(surface.state, abi::FRAME_READY);
        assert_eq!(surface.identity.session_epoch, request.session_epoch);
        assert_eq!(surface.validate_cpu(request.session_epoch), Ok(()));
        let lease = unsafe { abi::CpuFrame::adopt(surface, request.session_epoch) }
            .expect("frame lease adopts");
        drop(lease);

        error = abi::Error::default();
        assert_eq!(unsafe { close(output.session, &mut error) }, abi::OK);
        error = abi::Error::default();
        assert_eq!(
            unsafe { super::state(output.session, &mut state, &mut error) },
            abi::INVALID_ARGUMENT
        );
    }
}

#[cfg(target_os="emscripten")]
unsafe extern "C" fn web_tick(handle: abi::Session, ns: u64, out: *mut abi::FrameIdentity, error: *mut abi::Error) -> abi::Status {
    boundary(error, || {
        let session = live_session(handle)?;
        if out.is_null() { return Err(invalid("LUCA_REQUEST", "frame identity is required")); }
        let id = session.web_advance(ns / 1000)?;
        unsafe { out.write(id) };
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn test_browser(root: &Path) -> shinki_emu_sdk::vfs::Browser {
    // SAFETY: these static core callbacks are resident for the full test.
    let table = unsafe { API.table::<abi::VfsV1>(abi::VFS_EXTENSION, abi::VfsV1::HEADER) }
        .unwrap().unwrap();
    unsafe { shinki_emu_sdk::vfs::Browser::open(table, root) }.unwrap()
}

fn mount_tree(tree: abi::FileTreeV1) -> std::io::Result<Box<dyn shinki_emu_sdk::vfs::ReadOnlyVfs>> {
    // SAFETY: the VFS host retains the tree until the session closes.
    crate::profile::vfs::mount_tree(unsafe { shinki_emu_sdk::vfs::FileTreeVfs::new(tree)? })
}
