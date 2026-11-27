//! ABI definitions from libmpv's stable client/render API (API major 2).
//! The library stays loaded until every handle and render context is destroyed.
use libloading::Library;
use std::ffi::{c_char, c_double, c_int, c_ulong, c_void};

#[repr(C)]
pub(super) struct Event {
    pub id: c_int,
    pub error: c_int,
    pub userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub(super) struct Property {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
pub(super) struct EndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
    pub playlist_insert_id: i64,
    pub playlist_insert_num_entries: c_int,
}

#[repr(C)]
pub(super) struct RenderParam {
    pub kind: c_int,
    pub data: *mut c_void,
}

impl RenderParam {
    pub fn end() -> Self {
        Self {
            kind: 0,
            data: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
pub(super) struct OpenGlInit {
    pub get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    pub context: *mut c_void,
}

#[repr(C)]
pub(super) struct OpenGlFbo {
    pub fbo: c_int,
    pub width: c_int,
    pub height: c_int,
    pub format: c_int,
}

type Callback = Option<unsafe extern "C" fn(*mut c_void)>;

macro_rules! api {
    ($($name:ident: $ty:ty),* $(,)?) => {
        pub(super) struct Api {
            $(pub $name: $ty,)*
            _library: Library,
        }
        impl Api {
            pub fn load() -> Result<Self, String> {
                // SAFETY: load the system libmpv ABI, never a user-supplied library path.
                let library = unsafe { Library::new("libmpv.so.2") }
                    .map_err(|_| "libmpv.so.2 is unavailable. Install your distribution's libmpv2 package.".to_owned())?;
                // SAFETY: signatures below match the stable API-major-2 C headers.
                unsafe {
                    $(let $name = *library.get::<$ty>(
                        concat!(stringify!($name), "\0").as_bytes()
                    ).map_err(|_| concat!("libmpv is missing ", stringify!($name)).to_owned())?;)*
                    Ok(Self { $($name,)* _library: library })
                }
            }
        }
    };
}

api! {
    mpv_client_api_version: unsafe extern "C" fn() -> c_ulong,
    mpv_create: unsafe extern "C" fn() -> *mut c_void,
    mpv_set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    mpv_initialize: unsafe extern "C" fn(*mut c_void) -> c_int,
    mpv_command_async: unsafe extern "C" fn(*mut c_void, u64, *const *const c_char) -> c_int,
    mpv_observe_property: unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int) -> c_int,
    mpv_wait_event: unsafe extern "C" fn(*mut c_void, c_double) -> *const Event,
    mpv_error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    mpv_terminate_destroy: unsafe extern "C" fn(*mut c_void),
    mpv_render_context_create: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut RenderParam) -> c_int,
    mpv_render_context_set_update_callback: unsafe extern "C" fn(*mut c_void, Callback, *mut c_void),
    mpv_render_context_render: unsafe extern "C" fn(*mut c_void, *mut RenderParam) -> c_int,
    mpv_render_context_free: unsafe extern "C" fn(*mut c_void),
}
