//! virglrenderer, the usual library for virtio-gpu 3D: the guest's Mesa (its virgl driver)
//! sends Gallium command streams, which the library replays with OpenGL on the host's GPU.
//! It is loaded at run time from the firmware folder, so VirtualMachine runs without it and
//! the GPU stays 2D.
//!
//! OpenGL contexts belong to one thread: every call runs on the renderer thread, which owns
//! the WGL contexts of a hidden window. The device posts work to it in order and waits only
//! for what answers the guest. Fences come back through a callback as the host GPU finishes
//! the work before them.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HMODULE, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC};
use windows_sys::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA,
    PIXELFORMATDESCRIPTOR, SetPixelFormat, wglCreateContext, wglDeleteContext, wglGetCurrentContext,
    wglGetProcAddress, wglMakeCurrent,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW, WS_POPUP,
};

use super::lock;
use crate::firmware;

/// How often the renderer checks the host GPU's progress while fences wait.
const POLL: Duration = Duration::from_millis(1);
/// How long the renderer spins on fences before polling at timer ticks.
const SPIN: Duration = Duration::from_millis(4);
/// The capability sets virglrenderer may describe: VIRGL and VIRGL2.
const CAPSETS: [u32; 2] = [1, 2];

// WGL_ARB_create_context and WGL_ARB_create_context_profile.
const WGL_CONTEXT_MAJOR_VERSION_ARB: i32 = 0x2091;
const WGL_CONTEXT_MINOR_VERSION_ARB: i32 = 0x2092;
const WGL_CONTEXT_PROFILE_MASK_ARB: i32 = 0x9126;
const WGL_CONTEXT_CORE_PROFILE_BIT_ARB: i32 = 1;
const WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB: i32 = 2;

// virglrenderer.h, callbacks version 1.
#[repr(C)]
struct IoVec {
    base: *mut c_void,
    len: usize,
}

/// A region of a resource, in texels (layers for depth).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Box3 {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

/// RESOURCE_CREATE_3D's fields, in virglrenderer's order.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
struct GlContextParam {
    version: i32,
    shared: bool,
    major: i32,
    minor: i32,
}

#[repr(C)]
struct Callbacks {
    version: i32,
    write_fence: extern "C" fn(*mut c_void, u32),
    create_gl_context: extern "C" fn(*mut c_void, i32, *mut GlContextParam) -> *mut c_void,
    destroy_gl_context: extern "C" fn(*mut c_void, *mut c_void),
    make_current: extern "C" fn(*mut c_void, i32, *mut c_void) -> i32,
}

static CALLBACKS: Callbacks = Callbacks {
    version: 1,
    write_fence,
    create_gl_context,
    destroy_gl_context,
    make_current,
};

/// The library's entry points.
struct Api {
    init: unsafe extern "C" fn(*mut c_void, i32, *mut Callbacks) -> i32,
    poll: unsafe extern "C" fn(),
    cleanup: unsafe extern "C" fn(*mut c_void),
    reset: unsafe extern "C" fn(),
    get_cap_set: unsafe extern "C" fn(u32, *mut u32, *mut u32),
    fill_caps: unsafe extern "C" fn(u32, u32, *mut c_void),
    context_create: unsafe extern "C" fn(u32, u32, *const u8) -> i32,
    context_destroy: unsafe extern "C" fn(u32),
    submit_cmd: unsafe extern "C" fn(*mut c_void, i32, i32) -> i32,
    resource_create: unsafe extern "C" fn(*mut ResourceArgs, *mut IoVec, u32) -> i32,
    resource_unref: unsafe extern "C" fn(u32),
    attach_iov: unsafe extern "C" fn(i32, *mut IoVec, i32) -> i32,
    detach_iov: unsafe extern "C" fn(i32, *mut *mut IoVec, *mut i32),
    ctx_attach_resource: unsafe extern "C" fn(i32, i32),
    ctx_detach_resource: unsafe extern "C" fn(i32, i32),
    transfer_read_iov: unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut Box3, u64, *mut IoVec, i32) -> i32,
    transfer_write_iov: unsafe extern "C" fn(u32, u32, i32, u32, u32, *mut Box3, u64, *mut IoVec, u32) -> i32,
    create_fence: unsafe extern "C" fn(i32, u32) -> i32,
    get_cursor_data: unsafe extern "C" fn(u32, *mut u32, *mut u32) -> *mut c_void,
    /// The C runtime's `free`, for what the library allocated (cursor images).
    free: unsafe extern "C" fn(*mut c_void),
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// `name`'s address in `module` as a function pointer of type `F`.
///
/// # Safety
/// `F` must be a function pointer type matching the export's real signature.
unsafe fn symbol<F: Copy>(module: HMODULE, name: &str) -> Result<F, String> {
    let name_z = format!("{name}\0");
    // SAFETY: a loaded module and a NUL-terminated name.
    let address = unsafe { GetProcAddress(module, name_z.as_ptr()) }.ok_or_else(|| format!("{name} not found"))?;
    assert_eq!(size_of::<F>(), size_of_val(&address));
    // SAFETY: both are function pointers; the caller vouches for the signature.
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

impl Api {
    fn load() -> Result<Self, String> {
        let path = firmware::path(firmware::VIRGL).ok_or_else(|| format!("{} not found", firmware::VIRGL))?;
        let path_w = wide(&path.to_string_lossy());
        // SAFETY: a NUL-terminated path. The altered search path finds libepoxy and the GCC
        // runtime next to it.
        let module = unsafe { LoadLibraryExW(path_w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
        if module.is_null() {
            return Err(format!("cannot load {}: {}", path.display(), std::io::Error::last_os_error()));
        }
        let runtime_w = wide("msvcrt.dll");
        // SAFETY: the library imports msvcrt, so it is loaded.
        let runtime = unsafe { GetModuleHandleW(runtime_w.as_ptr()) };
        // SAFETY: the signatures are virglrenderer.h's (1.x) and the C runtime's.
        unsafe {
            Ok(Self {
                init: symbol(module, "virgl_renderer_init")?,
                poll: symbol(module, "virgl_renderer_poll")?,
                cleanup: symbol(module, "virgl_renderer_cleanup")?,
                reset: symbol(module, "virgl_renderer_reset")?,
                get_cap_set: symbol(module, "virgl_renderer_get_cap_set")?,
                fill_caps: symbol(module, "virgl_renderer_fill_caps")?,
                context_create: symbol(module, "virgl_renderer_context_create")?,
                context_destroy: symbol(module, "virgl_renderer_context_destroy")?,
                submit_cmd: symbol(module, "virgl_renderer_submit_cmd")?,
                resource_create: symbol(module, "virgl_renderer_resource_create")?,
                resource_unref: symbol(module, "virgl_renderer_resource_unref")?,
                attach_iov: symbol(module, "virgl_renderer_resource_attach_iov")?,
                detach_iov: symbol(module, "virgl_renderer_resource_detach_iov")?,
                ctx_attach_resource: symbol(module, "virgl_renderer_ctx_attach_resource")?,
                ctx_detach_resource: symbol(module, "virgl_renderer_ctx_detach_resource")?,
                transfer_read_iov: symbol(module, "virgl_renderer_transfer_read_iov")?,
                transfer_write_iov: symbol(module, "virgl_renderer_transfer_write_iov")?,
                create_fence: symbol(module, "virgl_renderer_create_fence")?,
                get_cursor_data: symbol(module, "virgl_renderer_get_cursor_data")?,
                free: symbol(runtime, "free")?,
            })
        }
    }
}

type CreateContextAttribs = unsafe extern "system" fn(HDC, HGLRC, *const i32) -> HGLRC;

/// The window system side virglrenderer calls back into: GL contexts on a hidden window, and
/// the last fence it reported.
struct Winsys {
    window: HWND,
    dc: HDC,
    create_context: CreateContextAttribs,
    signalled: u32,
}

impl Winsys {
    /// A hidden window with an OpenGL pixel format, and wglCreateContextAttribsARB.
    fn new() -> Result<Self, String> {
        let class = wide("VirtualMachineVirgl");
        let title = wide("");
        // SAFETY: plain Win32 calls with valid, NUL-terminated strings; the window is never
        // shown, so it needs no message loop.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let description = WNDCLASSW {
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when a previous machine of this process registered it.
            RegisterClassW(&description);
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                16,
                16,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if window.is_null() {
                return Err(format!("cannot create the GL window: {}", std::io::Error::last_os_error()));
            }
            let dc = GetDC(window);
            let format = PIXELFORMATDESCRIPTOR {
                nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                cAlphaBits: 8,
                cDepthBits: 24,
                cStencilBits: 8,
                ..std::mem::zeroed()
            };
            let index = ChoosePixelFormat(dc, &format);
            if index == 0 || SetPixelFormat(dc, index, &format) == 0 {
                DestroyWindow(window);
                return Err("no OpenGL pixel format".into());
            }
            // wglCreateContextAttribsARB comes from the driver, through a context.
            let legacy = wglCreateContext(dc);
            let create_context = (!legacy.is_null() && wglMakeCurrent(dc, legacy) != 0)
                .then(|| wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr().cast()))
                .flatten();
            wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
            if !legacy.is_null() {
                wglDeleteContext(legacy);
            }
            let Some(create_context) = create_context else {
                DestroyWindow(window);
                return Err("the OpenGL driver has no wglCreateContextAttribsARB".into());
            };
            Ok(Self {
                window,
                dc,
                create_context: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateContextAttribs>(
                    create_context,
                ),
                signalled: 0,
            })
        }
    }
}

impl Drop for Winsys {
    fn drop(&mut self) {
        // SAFETY: our window, on the thread that created it.
        unsafe {
            wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
            DestroyWindow(self.window);
        }
    }
}

extern "C" fn write_fence(cookie: *mut c_void, fence: u32) {
    // SAFETY: the cookie is the renderer thread's Winsys, alive while the library runs, and
    // the library calls back on that thread only (no asynchronous fence callbacks).
    let winsys = unsafe { &mut *cookie.cast::<Winsys>() };
    winsys.signalled = fence;
}

extern "C" fn create_gl_context(cookie: *mut c_void, _scanout: i32, param: *mut GlContextParam) -> *mut c_void {
    // SAFETY: as in `write_fence`; the parameters are the library's, valid for the call.
    let (winsys, param) = unsafe { (&*cookie.cast::<Winsys>(), &*param) };
    // Sub-contexts share objects with the current one (the library's main context), as
    // QEMU's SDL display does.
    // SAFETY: plain WGL calls on this thread.
    let share = if param.shared { unsafe { wglGetCurrentContext() } } else { std::ptr::null_mut() };
    let profile = if (param.major, param.minor) >= (3, 2) {
        WGL_CONTEXT_CORE_PROFILE_BIT_ARB
    } else {
        WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB
    };
    let attributes = [
        WGL_CONTEXT_MAJOR_VERSION_ARB,
        param.major,
        WGL_CONTEXT_MINOR_VERSION_ARB,
        param.minor,
        WGL_CONTEXT_PROFILE_MASK_ARB,
        profile,
        0,
    ];
    // SAFETY: the window's DC has a GL pixel format; the list ends with 0. A version the
    // driver lacks gives null, and the library tries the next one.
    unsafe { (winsys.create_context)(winsys.dc, share, attributes.as_ptr()) }
}

extern "C" fn destroy_gl_context(_cookie: *mut c_void, context: *mut c_void) {
    // SAFETY: a context made by `create_gl_context`.
    unsafe { wglDeleteContext(context) };
}

extern "C" fn make_current(cookie: *mut c_void, _scanout: i32, context: *mut c_void) -> i32 {
    // SAFETY: as in `write_fence`.
    let winsys = unsafe { &*cookie.cast::<Winsys>() };
    // SAFETY: our DC and one of our contexts (or null, to release).
    if unsafe { wglMakeCurrent(winsys.dc, context) } != 0 { 0 } else { -1 }
}

/// A capability set the guest's Mesa reads: its id, highest version and size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capset {
    pub id: u32,
    pub version: u32,
    pub size: u32,
}

/// What lives on the renderer thread.
struct Renderer {
    api: Api,
    /// Boxed: the library keeps its address as the callbacks' cookie.
    winsys: Box<Winsys>,
    /// Guest memory behind each resource; the library keeps pointers into these arrays.
    backings: HashMap<u32, Vec<IoVec>>,
    /// The last fence created, and the last told to the device.
    created: u32,
    reported: u32,
}

impl Renderer {
    fn start() -> Result<(Self, Vec<Capset>), String> {
        let api = Api::load()?;
        let mut winsys = Box::new(Winsys::new()?);
        let cookie = (&mut *winsys as *mut Winsys).cast();
        // SAFETY: the cookie outlives the library's use (cleanup runs before it drops); the
        // library keeps the callbacks' address and never writes them. Flags 0: our
        // contexts, no EGL or GLX of its own.
        let status = unsafe { (api.init)(cookie, 0, (&raw const CALLBACKS).cast_mut()) };
        if status != 0 {
            return Err(format!("virgl_renderer_init failed ({status}): no usable OpenGL 3.x or 4.x context"));
        }
        let capsets = CAPSETS
            .iter()
            .filter_map(|&id| {
                let (mut version, mut size) = (0, 0);
                // SAFETY: two out-parameters.
                unsafe { (api.get_cap_set)(id, &mut version, &mut size) };
                (version > 0 && size > 0).then_some(Capset { id, version, size })
            })
            .collect();
        let renderer = Self {
            api,
            winsys,
            backings: HashMap::new(),
            created: 0,
            reported: 0,
        };
        Ok((renderer, capsets))
    }

    fn waiting(&self) -> bool {
        self.created != self.reported
    }

    /// Lets the library retire finished fences: the latest, when it is new.
    fn poll(&mut self) -> Option<u32> {
        // SAFETY: on the renderer thread, after init.
        unsafe { (self.api.poll)() };
        let signalled = self.winsys.signalled;
        (signalled != self.reported).then(|| {
            self.reported = signalled;
            signalled
        })
    }

    fn detach(&mut self, id: u32) {
        if self.backings.contains_key(&id) {
            let (mut iov, mut count) = (std::ptr::null_mut(), 0);
            // SAFETY: the library hands back our own array, which we then drop.
            unsafe { (self.api.detach_iov)(id as i32, &mut iov, &mut count) };
            self.backings.remove(&id);
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: on the renderer thread; the cookie is still alive.
        unsafe { (self.api.cleanup)((&mut *self.winsys as *mut Winsys).cast()) };
    }
}

type Job = Box<dyn FnOnce(&mut Renderer) + Send>;

/// The device's handle on the renderer thread.
pub struct Virgl {
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    capsets: Vec<Capset>,
}

impl Virgl {
    /// Loads the library and starts the renderer; `fenced` hears of each fence the host GPU
    /// passes, from the renderer thread. An error says why the GPU should stay 2D.
    pub fn start(fenced: impl Fn(u32) + Send + 'static) -> Result<Self, String> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (started, outcome) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("virtualmachine-virgl".into())
            .spawn(move || {
                // The library is one per process: a renderer starts once the last one
                // (a machine before a reset) has cleaned up.
                static ONE_RENDERER: Mutex<()> = Mutex::new(());
                let _only = lock(&ONE_RENDERER);
                match Renderer::start() {
                    Ok((renderer, capsets)) => {
                        let _ = started.send(Ok(capsets));
                        serve(renderer, &inbox, &fenced);
                    }
                    Err(err) => {
                        let _ = started.send(Err(err));
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        let capsets = outcome.recv().map_err(|_| "the renderer thread died".to_owned())??;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            capsets,
        })
    }

    pub fn capsets(&self) -> &[Capset] {
        &self.capsets
    }

    /// Runs `work` on the renderer thread after what was posted before; does not wait.
    fn post(&self, work: impl FnOnce(&mut Renderer) + Send + 'static) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Box::new(work));
        }
    }

    /// Runs `work` on the renderer thread and waits for its result.
    fn call<R: Send + 'static>(&self, work: impl FnOnce(&mut Renderer) -> R + Send + 'static) -> Option<R> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(move |renderer| {
            let _ = reply.send(work(renderer));
        });
        answer.recv().ok()
    }

    /// Capability set `id` at `version`, as the guest's Mesa reads it.
    pub fn capset(&self, id: u32, version: u32) -> Option<Vec<u8>> {
        let size = self.capsets.iter().find(|capset| capset.id == id)?.size;
        self.call(move |renderer| {
            let mut caps = vec![0u8; size as usize];
            // SAFETY: the buffer has the size the library gave for this set.
            unsafe { (renderer.api.fill_caps)(id, version, caps.as_mut_ptr().cast()) };
            caps
        })
    }

    pub fn create_context(&self, id: u32, name: Vec<u8>) -> bool {
        self.call(move |renderer| {
            // SAFETY: the name's length goes with it.
            unsafe { (renderer.api.context_create)(id, name.len() as u32, name.as_ptr()) == 0 }
        })
        .unwrap_or(false)
    }

    pub fn destroy_context(&self, id: u32) {
        // SAFETY: the library ignores unknown contexts.
        self.post(move |renderer| unsafe { (renderer.api.context_destroy)(id) });
    }

    /// Lets context `context` use resource `resource` (or no longer, with `attach` false).
    pub fn attach_resource(&self, context: u32, resource: u32, attach: bool) {
        self.post(move |renderer| {
            let call = if attach { renderer.api.ctx_attach_resource } else { renderer.api.ctx_detach_resource };
            // SAFETY: the library ignores unknown ids.
            unsafe { call(context as i32, resource as i32) };
        });
    }

    /// Replays a command stream in `context`. Posted: the guest goes on while the host GPU
    /// works; fences tell it when that is done.
    pub fn submit(&self, context: u32, mut commands: Vec<u32>) {
        // A rejected stream marks its context as lost, which the library reports itself.
        // SAFETY: the buffer holds `len` dwords.
        self.post(move |renderer| unsafe {
            (renderer.api.submit_cmd)(commands.as_mut_ptr().cast(), context as i32, commands.len() as i32);
        });
    }

    pub fn create_resource(&self, mut args: ResourceArgs) -> bool {
        self.call(move |renderer| {
            // SAFETY: the arguments live through the call; the backing comes later.
            unsafe { (renderer.api.resource_create)(&mut args, std::ptr::null_mut(), 0) == 0 }
        })
        .unwrap_or(false)
    }

    pub fn unref(&self, id: u32) {
        self.post(move |renderer| {
            renderer.detach(id);
            // SAFETY: the library ignores unknown ids.
            unsafe { (renderer.api.resource_unref)(id) };
        });
    }

    /// Gives resource `id` its guest memory: host addresses and lengths of guest RAM, which
    /// stays mapped as long as the machine (and so this renderer) lives.
    pub fn attach_backing(&self, id: u32, pieces: Vec<(usize, usize)>) -> bool {
        self.call(move |renderer| {
            renderer.detach(id);
            let mut iov: Vec<IoVec> = pieces.into_iter().map(|(base, len)| IoVec { base: base as *mut c_void, len }).collect();
            // SAFETY: the array stays in `backings`, unmoved, until detached.
            let status = unsafe { (renderer.api.attach_iov)(id as i32, iov.as_mut_ptr(), iov.len() as i32) };
            if status == 0 {
                renderer.backings.insert(id, iov);
            }
            status == 0
        })
        .unwrap_or(false)
    }

    pub fn detach_backing(&self, id: u32) {
        self.call(move |renderer| renderer.detach(id));
    }

    /// Copies `area` between resource `id` and its guest memory (from `offset`, lines and
    /// layers `stride` and `layer_stride` bytes apart; 0 for packed).
    #[allow(clippy::too_many_arguments)]
    pub fn transfer(
        &self,
        to_host: bool,
        id: u32,
        context: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut area: Box3,
        offset: u64,
    ) -> bool {
        self.call(move |renderer| {
            let null = std::ptr::null_mut();
            // SAFETY: no iovec given: the library uses the resource's attached backing.
            let status = unsafe {
                if to_host {
                    (renderer.api.transfer_write_iov)(id, context, level as i32, stride, layer_stride, &mut area, offset, null, 0)
                } else {
                    (renderer.api.transfer_read_iov)(id, context, level, stride, layer_stride, &mut area, offset, null, 0)
                }
            };
            status == 0
        })
        .unwrap_or(false)
    }

    /// Reads `area` of resource `id` (a 2D image `width` texels wide, 4 bytes each) into the
    /// same place of `pixels`, after the work posted before; `order` then puts each pixel's
    /// bytes in BGRA order (see `gpu::byte_order`). Does not wait.
    pub fn read(&self, id: u32, width: u32, mut area: Box3, pixels: Arc<Mutex<Vec<u8>>>, order: Option<[usize; 4]>) {
        self.post(move |renderer| {
            let mut pixels = lock(&pixels);
            let stride = width as usize * 4;
            let offset = area.y as usize * stride + area.x as usize * 4;
            let mut iov = IoVec { base: pixels.as_mut_ptr().cast(), len: pixels.len() };
            let started = crate::stats::start();
            // SAFETY: the library checks the area against the iovec's length; the buffer is
            // locked for the call.
            let status = unsafe {
                (renderer.api.transfer_read_iov)(id, 0, 0, stride as u32, 0, &mut area, offset as u64, &mut iov, 1)
            };
            crate::stats::finish(crate::stats::Key::Cost("gpu readback"), started);
            let Some(order) = order.filter(|_| status == 0) else {
                return;
            };
            for line in area.y as usize..(area.y + area.height) as usize {
                let start = line * stride + area.x as usize * 4;
                for pixel in pixels[start..start + area.width as usize * 4].as_chunks_mut::<4>().0 {
                    *pixel = order.map(|index| pixel[index]);
                }
            }
        });
    }

    /// Runs `work` on the renderer thread after what was posted before.
    pub fn then(&self, work: impl FnOnce() + Send + 'static) {
        self.post(move |_| work());
    }

    /// Resource `id`'s image as a pointer: width, height and BGRA pixels.
    pub fn cursor(&self, id: u32) -> Option<(u32, u32, Vec<u8>)> {
        self.call(move |renderer| {
            let (mut width, mut height) = (0, 0);
            // SAFETY: the library allocates width * height pixels, or returns null.
            let data = unsafe { (renderer.api.get_cursor_data)(id, &mut width, &mut height) };
            if data.is_null() {
                return None;
            }
            let length = width as usize * height as usize * 4;
            // SAFETY: as above; copied, then freed with the library's allocator.
            let pixels = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) }.to_vec();
            unsafe { (renderer.api.free)(data) };
            Some((width, height, pixels))
        })
        .flatten()
    }

    /// A fence after everything posted so far: `fenced` hears of it once the host GPU is
    /// through.
    pub fn create_fence(&self, fence: u32) {
        self.post(move |renderer| {
            // SAFETY: plain call; the id comes back through `write_fence`.
            unsafe { (renderer.api.create_fence)(fence as i32, 0) };
            renderer.created = fence;
        });
    }

    /// Drops every context and resource, as the guest's driver starts over.
    pub fn reset(&self) {
        self.call(|renderer| {
            // SAFETY: on the renderer thread. The resources go, so their backings can.
            unsafe { (renderer.api.reset)() };
            renderer.backings.clear();
            renderer.winsys.signalled = 0;
            (renderer.created, renderer.reported) = (0, 0);
        });
    }
}

impl Drop for Virgl {
    fn drop(&mut self) {
        // The thread ends when its queue closes, cleaning the library up before a next
        // machine of this process starts it again.
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The renderer thread: runs jobs in order, and polls the GPU's progress while fences wait.
fn serve(mut renderer: Renderer, inbox: &Receiver<Job>, fenced: &dyn Fn(u32)) {
    // When something last happened: the GPU usually finishes within a few hundred
    // microseconds, far below a timer tick, so the thread spins that long before sleeping.
    let mut active = Instant::now();
    loop {
        let job = if !renderer.waiting() {
            match inbox.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            }
        } else if active.elapsed() < SPIN {
            match inbox.try_recv() {
                Ok(job) => Some(job),
                Err(TryRecvError::Empty) => {
                    std::thread::yield_now();
                    None
                }
                Err(TryRecvError::Disconnected) => break,
            }
        } else {
            match inbox.recv_timeout(POLL) {
                Ok(job) => Some(job),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        if let Some(job) = job {
            job(&mut renderer);
            active = Instant::now();
        }
        if renderer.waiting()
            && let Some(fence) = renderer.poll()
        {
            fenced(fence);
            active = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs where the library is found; elsewhere there is nothing to start.
    #[test]
    fn starts_and_describes_its_capability_sets() {
        if firmware::path(firmware::VIRGL).is_none() {
            return;
        }
        let virgl = Virgl::start(|_| {}).expect("virglrenderer starts");
        let virgl_set = virgl.capsets().iter().find(|capset| capset.id == 1).copied().expect("the VIRGL set");
        let caps = virgl.capset(1, virgl_set.version).expect("caps");
        assert_eq!(caps.len(), virgl_set.size as usize);
        // Its first word is the set's own version.
        assert!(u32::from_le_bytes(caps[0..4].try_into().unwrap()) > 0, "{:?}", &caps[..16]);
        println!("{:?}", virgl.capsets());
    }
}
