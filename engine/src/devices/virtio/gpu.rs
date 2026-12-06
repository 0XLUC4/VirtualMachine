//! A virtio GPU (type 16). In 2D, the guest draws into its own memory, copies what changed
//! into host-side resources (TRANSFER_TO_HOST_2D) and says what to show (SET_SCANOUT,
//! RESOURCE_FLUSH). The pointer is a separate 64x64 image (the cursor queue), which the
//! window shows as the host's own cursor: moving it costs the guest nothing.
//!
//! The card is also a bochs-display, as QEMU's virtio-vga: firmware and boot loaders draw
//! through its framebuffer and DISPI registers until Linux's virtio_gpu driver takes over.
//! Two separate cards would give Linux two monitors (bochs-drm binds the other one); being
//! one VGA-class device, the driver also removes the firmware framebuffer as it starts.
//!
//! With 3D (virgl), Mesa in the guest renders through virglrenderer on the host's GPU
//! (`virgl.rs`): 3D resources and contexts live there, fenced requests are answered once the
//! host GPU passes their fence, and a shown 3D resource is read back into host memory at each
//! flush, so the window takes the same path as in 2D. 2D resources stay as they are.
//!
//! Queues: control (0) and cursor (1). The window asks for a new display size through
//! `Display::request_size`; the guest learns it from a configuration change event.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, Weak};

use super::virgl::{Box3, ResourceArgs, Virgl};
use super::{BAR, Chain, Pci, Queues, Virtio, VirtioDevice, lock};
use crate::devices::display::{self, BochsDisplay, Screen};
use crate::devices::pci::{Function, PciDevice};
use crate::devices::Interrupts;
use crate::error::Result;
use crate::kick::Doorbell;
use crate::memory::Dma;

const DEVICE_TYPE: u16 = 16;
/// Feature: 3D through virgl command streams.
const FEATURE_VIRGL: u64 = 1 << 0;
/// Feature: the device hands out EDID blobs.
const FEATURE_EDID: u64 = 1 << 1;
const CONTROL: usize = 0;
const CURSOR: usize = 1;
const EVENT_DISPLAY: u32 = 1;
const FLAG_FENCE: u32 = 1;
const HEADER: usize = 24;
const MAX_SCANOUTS: usize = 16;
/// Host memory all resources may take together: a few screens of the largest size.
const MEMORY_BUDGET: usize = 256 << 20;
const MAX_DIMENSION: u32 = 16384;
const MAX_BACKING_ENTRIES: u32 = 1 << 18;
/// Drivers use 64x64 pointers; a little more is tolerated.
const MAX_CURSOR: u32 = 256;
/// The largest display the window may ask for.
pub const MAX_SIZE: (u32, u32) = (3840, 2400);
pub const MIN_SIZE: (u32, u32) = (640, 480);

// Commands.
const GET_DISPLAY_INFO: u32 = 0x0100;
const RESOURCE_CREATE_2D: u32 = 0x0101;
const RESOURCE_UNREF: u32 = 0x0102;
const SET_SCANOUT: u32 = 0x0103;
const RESOURCE_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const RESOURCE_DETACH_BACKING: u32 = 0x0107;
const GET_CAPSET_INFO: u32 = 0x0108;
const GET_CAPSET: u32 = 0x0109;
const GET_EDID: u32 = 0x010A;
const CTX_CREATE: u32 = 0x0200;
const CTX_DESTROY: u32 = 0x0201;
const CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CTX_DETACH_RESOURCE: u32 = 0x0203;
const RESOURCE_CREATE_3D: u32 = 0x0204;
const TRANSFER_TO_HOST_3D: u32 = 0x0205;
const TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const SUBMIT_3D: u32 = 0x0207;
const UPDATE_CURSOR: u32 = 0x0300;
const MOVE_CURSOR: u32 = 0x0301;
// Answers.
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const OK_CAPSET_INFO: u32 = 0x1102;
const OK_CAPSET: u32 = 0x1103;
const OK_EDID: u32 = 0x1104;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const ERR_INVALID_PARAMETER: u32 = 0x1205;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn parse(bytes: &[u8], at: usize) -> Option<Self> {
        Some(Self {
            x: u32_at(bytes, at)?,
            y: u32_at(bytes, at + 4)?,
            width: u32_at(bytes, at + 8)?,
            height: u32_at(bytes, at + 12)?,
        })
    }

    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Whether the rectangle lies inside a `width` x `height` image.
    fn fits(&self, width: u32, height: u32) -> bool {
        self.x.checked_add(self.width).is_some_and(|right| right <= width)
            && self.y.checked_add(self.height).is_some_and(|bottom| bottom <= height)
    }

    fn intersect(&self, other: &Rect) -> Option<Rect> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        (left < right && top < bottom).then(|| Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    fn union(&self, other: &Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        Rect {
            x: left,
            y: top,
            width: (self.x + self.width).max(other.x + other.width) - left,
            height: (self.y + self.height).max(other.y + other.height) - top,
        }
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// A control command's name, for `stats`.
fn command_name(kind: u32) -> &'static str {
    match kind {
        SET_SCANOUT => "gpu set scanout",
        RESOURCE_FLUSH => "gpu flush",
        TRANSFER_TO_HOST_2D => "gpu transfer 2d",
        RESOURCE_CREATE_2D | RESOURCE_CREATE_3D => "gpu create",
        RESOURCE_UNREF => "gpu unref",
        RESOURCE_ATTACH_BACKING => "gpu attach",
        RESOURCE_DETACH_BACKING => "gpu detach",
        TRANSFER_TO_HOST_3D => "gpu transfer to host 3d",
        TRANSFER_FROM_HOST_3D => "gpu transfer from host 3d",
        SUBMIT_3D => "gpu submit",
        _ => "gpu other",
    }
}

/// The 3D context a request runs in.
fn context_id(request: &[u8]) -> u32 {
    u32_at(request, 16).unwrap_or(0)
}

/// RESOURCE_ATTACH_BACKING's scatter list: guest addresses and lengths.
fn backing_entries(request: &[u8]) -> std::result::Result<Vec<(u64, u32)>, u32> {
    let count = u32_at(request, HEADER + 4).ok_or(ERR_INVALID_PARAMETER)?;
    if count > MAX_BACKING_ENTRIES {
        return Err(ERR_INVALID_PARAMETER);
    }
    (0..count as usize)
        .map(|index| {
            let at = HEADER + 8 + index * 16;
            Some((u64_at(request, at)?, u32_at(request, at + 8)?))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(ERR_INVALID_PARAMETER)
}

/// For each of blue, green, red and alpha, which byte of a guest pixel holds it. Resources
/// are kept as BGRA, what the window shows; Linux uses BGRX and BGRA anyway.
fn byte_order(format: u32) -> Option<[usize; 4]> {
    match format {
        1 | 2 => Some([0, 1, 2, 3]),     // B8G8R8A8, B8G8R8X8.
        3 | 4 => Some([3, 2, 1, 0]),     // A8R8G8B8, X8R8G8B8.
        67 | 134 => Some([2, 1, 0, 3]),  // R8G8B8A8, R8G8B8X8.
        68 | 121 => Some([1, 2, 3, 0]),  // X8B8G8R8, A8B8G8R8.
        _ => None,
    }
}

/// Guest memory behind a resource: a scatter list, read as one run of bytes.
struct Backing {
    entries: Vec<(u64, u32)>,
    /// Where each entry starts in the run.
    starts: Vec<u64>,
}

impl Backing {
    fn new(entries: Vec<(u64, u32)>) -> Self {
        let mut at = 0;
        let starts = entries
            .iter()
            .map(|&(_, length)| {
                let start = at;
                at += u64::from(length);
                start
            })
            .collect();
        Self { entries, starts }
    }

    /// Fills `out` from byte `offset` of the run; false past its end or outside RAM.
    fn read(&self, dma: &Dma, mut offset: u64, out: &mut [u8]) -> bool {
        let Some(mut index) = self.starts.partition_point(|&start| start <= offset).checked_sub(1) else {
            return false;
        };
        let mut done = 0;
        while done < out.len() {
            let Some(&(address, length)) = self.entries.get(index) else {
                return false;
            };
            let inside = offset - self.starts[index];
            index += 1;
            if inside >= u64::from(length) {
                continue;
            }
            let take = ((u64::from(length) - inside) as usize).min(out.len() - done);
            if !dma.read(address + inside, &mut out[done..done + take]) {
                return false;
            }
            done += take;
            offset += take as u64;
        }
        true
    }
}

/// A 2D image the guest created, kept as BGRA.
struct Resource {
    width: u32,
    height: u32,
    order: [usize; 4],
    pixels: Arc<Mutex<Vec<u8>>>,
    backing: Option<Backing>,
}

/// A 3D resource, held by virglrenderer. While shown, its pixels are read back into
/// `shadow`, which the window reads as a 2D resource's.
struct Resource3d {
    width: u32,
    height: u32,
    format: u32,
    shadow: Option<Arc<Mutex<Vec<u8>>>>,
}

impl Resource3d {
    fn shadow(&mut self) -> Arc<Mutex<Vec<u8>>> {
        let size = self.width as usize * self.height as usize * 4;
        self.shadow.get_or_insert_with(|| Arc::new(Mutex::new(vec![0u8; size]))).clone()
    }
}

/// The guest's pointer: a premultiplied BGRA image and the point in it that clicks.
#[derive(Debug)]
pub struct Cursor {
    pub width: u32,
    pub height: u32,
    pub hotspot: (u32, u32),
    pub pixels: Vec<u8>,
}

/// What scanout 0 shows: part of a resource.
#[derive(Clone)]
struct Scanout {
    pixels: Arc<Mutex<Vec<u8>>>,
    /// The resource's width, in pixels.
    stride: u32,
    rect: Rect,
}

/// What the device and the window share.
#[derive(Default)]
struct Output {
    scanout: Option<Scanout>,
    /// Counts the changes of the picture: flushes of what is shown, scanout changes.
    frame: u64,
    /// What changed since the window last looked, in scanout pixels.
    damage: Option<Rect>,
    cursor: Option<Arc<Cursor>>,
    /// Counts cursor image changes.
    cursor_serial: u64,
    /// Where the guest last put its pointer, in scanout pixels.
    cursor_position: (u32, u32),
    /// The display size the host offers: the guest picks it as its preferred mode.
    size: (u32, u32),
    /// Told of every change, from the processor's thread.
    listener: Option<Box<dyn Fn() + Send>>,
}

impl Output {
    fn changed(&self) {
        if let Some(listener) = &self.listener {
            listener();
        }
    }

    fn damage(&mut self, rect: Rect) {
        self.damage = Some(match self.damage {
            Some(damage) => damage.union(&rect),
            None => rect,
        });
        self.frame += 1;
        self.changed();
    }
}

/// The device side: resources and the commands that drive them.
pub struct Gpu {
    resources: HashMap<u32, Resource>,
    /// Host bytes the resources take.
    used: usize,
    /// Configuration events not yet cleared by the driver.
    events: u32,
    output: Arc<Mutex<Output>>,
    /// The 3D renderer, when the card has one.
    virgl: Option<Virgl>,
    resources_3d: HashMap<u32, Resource3d>,
    /// Answers held until the host GPU passes their fence: fence, request, answer, and
    /// when it was held (when `stats` counts).
    fenced: Vec<(u32, Chain, Vec<u8>, Option<std::time::Instant>)>,
    /// The 3D resource SET_SCANOUT just read whole, unchanged since: the flush that follows
    /// in the same page flip has nothing to read.
    fresh: Option<u32>,
    /// What scanout 0 shows, as the guest last set it: the window's `Output` follows once
    /// the pixels are read back.
    shown: Option<(u32, Rect)>,
}

/// An answer's type and the bytes after its header; or an error type.
type Answer = std::result::Result<(u32, Vec<u8>), u32>;

fn nodata() -> Answer {
    Ok((OK_NODATA, Vec::new()))
}

/// The answer header: the request's fence comes back, so the driver knows it is done.
fn header(kind: u32, request: &[u8]) -> Vec<u8> {
    let flags = u32_at(request, 4).unwrap_or(0) & FLAG_FENCE;
    let fence = if flags != 0 { u64_at(request, 8).unwrap_or(0) } else { 0 };
    let mut answer = Vec::with_capacity(HEADER);
    answer.extend(kind.to_le_bytes());
    answer.extend(flags.to_le_bytes());
    answer.extend(fence.to_le_bytes());
    answer.extend([0u8; 8]);
    answer
}

impl Gpu {
    fn new(output: Arc<Mutex<Output>>, virgl: Option<Virgl>) -> Self {
        Self {
            resources: HashMap::new(),
            used: 0,
            events: 0,
            output,
            virgl,
            resources_3d: HashMap::new(),
            fenced: Vec::new(),
            fresh: None,
            shown: None,
        }
    }

    /// Changes what the window sees. With 3D, after the renderer's work queued so far (a
    /// readback), so the picture never runs ahead of its pixels and the processor never
    /// waits for the host GPU.
    fn present(&self, change: impl FnOnce(&mut Output) + Send + 'static) {
        let output = self.output.clone();
        let apply = move || change(&mut lock(&output));
        match &self.virgl {
            Some(virgl) => virgl.then(apply),
            None => apply(),
        }
    }

    /// The display goes dark when `id` (or anything, with None) was shown.
    fn hide(&mut self, id: Option<u32>) {
        if self.shown.is_some_and(|(shown, _)| id.is_none_or(|id| id == shown)) {
            self.shown = None;
            self.present(|output| {
                output.scanout = None;
                output.frame += 1;
                output.changed();
            });
        }
    }

    /// Runs one control command; returns the whole answer.
    fn control(&mut self, request: &[u8], dma: &Dma) -> Vec<u8> {
        let started = crate::stats::start();
        let answer = match u32_at(request, 0) {
            Some(GET_DISPLAY_INFO) => Ok((OK_DISPLAY_INFO, self.display_info())),
            Some(GET_EDID) => self.edid(request),
            Some(RESOURCE_CREATE_2D) => self.create(request),
            Some(RESOURCE_UNREF) if self.is_3d(request, HEADER) => self.unref_3d(request),
            Some(RESOURCE_UNREF) => self.unref(request),
            Some(SET_SCANOUT) => self.set_scanout(request),
            Some(RESOURCE_FLUSH) => self.flush(request),
            Some(TRANSFER_TO_HOST_2D) => self.transfer(request, dma),
            Some(RESOURCE_ATTACH_BACKING) if self.is_3d(request, HEADER) => self.attach_3d(request, dma),
            Some(RESOURCE_ATTACH_BACKING) => self.attach(request),
            Some(RESOURCE_DETACH_BACKING) if self.is_3d(request, HEADER) => self.detach_3d(request),
            Some(RESOURCE_DETACH_BACKING) => self.detach(request),
            Some(GET_CAPSET_INFO) => self.capset_info(request),
            Some(GET_CAPSET) => self.capset(request),
            Some(CTX_CREATE) => self.create_context(request),
            Some(CTX_DESTROY) => self.destroy_context(request),
            Some(CTX_ATTACH_RESOURCE) => self.attach_to_context(request, true),
            Some(CTX_DETACH_RESOURCE) => self.attach_to_context(request, false),
            Some(RESOURCE_CREATE_3D) => self.create_3d(request),
            Some(TRANSFER_TO_HOST_3D) => self.transfer_3d(request, true),
            Some(TRANSFER_FROM_HOST_3D) => self.transfer_3d(request, false),
            Some(SUBMIT_3D) => self.submit(request),
            _ => Err(ERR_UNSPEC),
        };
        if started.is_some() {
            crate::stats::finish(crate::stats::Key::Cost(command_name(u32_at(request, 0).unwrap_or(0))), started);
        }
        let (kind, body) = answer.unwrap_or_else(|error| (error, Vec::new()));
        let mut bytes = header(kind, request);
        bytes.extend(body);
        bytes
    }

    fn size(&self) -> (u32, u32) {
        lock(&self.output).size
    }

    fn display_info(&self) -> Vec<u8> {
        let (width, height) = self.size();
        let mut body = vec![0u8; MAX_SCANOUTS * 24];
        body[8..12].copy_from_slice(&width.to_le_bytes());
        body[12..16].copy_from_slice(&height.to_le_bytes());
        body[16..20].copy_from_slice(&1u32.to_le_bytes()); // Enabled.
        body
    }

    fn edid(&self, request: &[u8]) -> Answer {
        if u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)? != 0 {
            return Err(ERR_INVALID_SCANOUT_ID);
        }
        let (width, height) = self.size();
        let edid = display::edid(width, height);
        let mut body = vec![0u8; 8 + 1024];
        body[0..4].copy_from_slice(&(edid.len() as u32).to_le_bytes());
        body[8..8 + edid.len()].copy_from_slice(&edid);
        Ok((OK_EDID, body))
    }

    fn create(&mut self, request: &[u8]) -> Answer {
        let field = |at| u32_at(request, HEADER + at).ok_or(ERR_INVALID_PARAMETER);
        let (id, format, width, height) = (field(0)?, field(4)?, field(8)?, field(12)?);
        if id == 0 || self.resources.contains_key(&id) || self.resources_3d.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        let order = byte_order(format).ok_or(ERR_INVALID_PARAMETER)?;
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(ERR_INVALID_PARAMETER);
        }
        let bytes = width as usize * height as usize * 4;
        if self.used + bytes > MEMORY_BUDGET {
            return Err(ERR_OUT_OF_MEMORY);
        }
        self.used += bytes;
        let pixels = Arc::new(Mutex::new(vec![0u8; bytes]));
        self.resources.insert(id, Resource { width, height, order, pixels, backing: None });
        nodata()
    }

    fn unref(&mut self, request: &[u8]) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let resource = self.resources.remove(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        self.used -= resource.width as usize * resource.height as usize * 4;
        self.hide(Some(id));
        nodata()
    }

    fn set_scanout(&mut self, request: &[u8]) -> Answer {
        let rect = Rect::parse(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let scanout = u32_at(request, HEADER + 16).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(request, HEADER + 20).ok_or(ERR_INVALID_PARAMETER)?;
        if scanout != 0 {
            return Err(ERR_INVALID_SCANOUT_ID);
        }
        if id == 0 || rect.is_empty() {
            // The driver turns the display off: the window goes back to the bochs side.
            self.hide(None);
            return nodata();
        }
        let (pixels, width, height) = match (self.resources.get(&id), self.resources_3d.get_mut(&id)) {
            (Some(resource), _) => (resource.pixels.clone(), resource.width, resource.height),
            (None, Some(resource)) => (resource.shadow(), resource.width, resource.height),
            (None, None) => return Err(ERR_INVALID_RESOURCE_ID),
        };
        if !rect.fits(width, height) {
            return Err(ERR_INVALID_PARAMETER);
        }
        self.read_back(id, rect);
        self.fresh = Some(id);
        self.shown = Some((id, rect));
        let scanout = Scanout { pixels, stride: width, rect };
        self.present(move |output| {
            output.scanout = Some(scanout);
            output.damage = None;
            output.damage(Rect { x: 0, y: 0, ..rect });
        });
        nodata()
    }

    fn flush(&mut self, request: &[u8]) -> Answer {
        let rect = Rect::parse(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(request, HEADER + 16).ok_or(ERR_INVALID_PARAMETER)?;
        if !self.resources.contains_key(&id) && !self.resources_3d.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        let shown = self.shown.filter(|&(shown, _)| shown == id).map(|(_, rect)| rect);
        let Some((shown, visible)) = shown.and_then(|shown| Some((shown, rect.intersect(&shown)?))) else {
            return nodata();
        };
        if self.fresh.take() != Some(id) {
            self.read_back(id, visible);
        }
        let damage = Rect { x: visible.x - shown.x, y: visible.y - shown.y, ..visible };
        self.present(move |output| output.damage(damage));
        nodata()
    }

    fn transfer(&mut self, request: &[u8], dma: &Dma) -> Answer {
        let rect = Rect::parse(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let offset = u64_at(request, HEADER + 16).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(request, HEADER + 24).ok_or(ERR_INVALID_PARAMETER)?;
        let resource = self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if !rect.fits(resource.width, resource.height) {
            return Err(ERR_INVALID_PARAMETER);
        }
        let backing = resource.backing.as_ref().ok_or(ERR_UNSPEC)?;
        let stride = resource.width as usize * 4;
        let row = rect.width as usize * 4;
        let identity = resource.order == [0, 1, 2, 3];
        let mut line = if identity { Vec::new() } else { vec![0u8; row] };
        let mut pixels = lock(&resource.pixels);
        for y in 0..rect.height as usize {
            // The guest's copy has the resource's layout: line y of the rectangle sits one
            // stride after the previous one, from `offset`.
            let source = offset + (stride * y) as u64;
            let target = (rect.y as usize + y) * stride + rect.x as usize * 4;
            let out = &mut pixels[target..target + row];
            if identity {
                if !backing.read(dma, source, out) {
                    return Err(ERR_UNSPEC);
                }
                continue;
            }
            if !backing.read(dma, source, &mut line) {
                return Err(ERR_UNSPEC);
            }
            for (pixel, guest) in out.as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<4>().0) {
                *pixel = resource.order.map(|index| guest[index]);
            }
        }
        nodata()
    }

    fn attach(&mut self, request: &[u8]) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let entries = backing_entries(request)?;
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        resource.backing = Some(Backing::new(entries));
        nodata()
    }

    fn detach(&mut self, request: &[u8]) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        resource.backing = None;
        nodata()
    }

    /// Whether the resource named at byte `at` of `request` is a 3D one.
    fn is_3d(&self, request: &[u8], at: usize) -> bool {
        u32_at(request, at).is_some_and(|id| self.resources_3d.contains_key(&id))
    }

    fn virgl(&self) -> std::result::Result<&Virgl, u32> {
        self.virgl.as_ref().ok_or(ERR_UNSPEC)
    }

    fn capset_info(&self, request: &[u8]) -> Answer {
        let index = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let capset = *self.virgl()?.capsets().get(index as usize).ok_or(ERR_INVALID_PARAMETER)?;
        let body = [capset.id, capset.version, capset.size, 0].iter().flat_map(|value| value.to_le_bytes()).collect();
        Ok((OK_CAPSET_INFO, body))
    }

    fn capset(&self, request: &[u8]) -> Answer {
        let field = |at| u32_at(request, HEADER + at).ok_or(ERR_INVALID_PARAMETER);
        let caps = self.virgl()?.capset(field(0)?, field(4)?).ok_or(ERR_INVALID_PARAMETER)?;
        Ok((OK_CAPSET, caps))
    }

    fn create_context(&mut self, request: &[u8]) -> Answer {
        let length = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?.min(64) as usize;
        let name = request.get(HEADER + 8..HEADER + 8 + length).ok_or(ERR_INVALID_PARAMETER)?;
        if !self.virgl()?.create_context(context_id(request), name.to_vec()) {
            return Err(ERR_UNSPEC);
        }
        nodata()
    }

    fn destroy_context(&mut self, request: &[u8]) -> Answer {
        self.virgl()?.destroy_context(context_id(request));
        nodata()
    }

    fn attach_to_context(&mut self, request: &[u8], attach: bool) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        self.virgl()?.attach_resource(context_id(request), id, attach);
        nodata()
    }

    fn create_3d(&mut self, request: &[u8]) -> Answer {
        let field = |index: usize| u32_at(request, HEADER + index * 4).ok_or(ERR_INVALID_PARAMETER);
        let args = ResourceArgs {
            handle: field(0)?,
            target: field(1)?,
            format: field(2)?,
            bind: field(3)?,
            width: field(4)?,
            height: field(5)?,
            depth: field(6)?,
            array_size: field(7)?,
            last_level: field(8)?,
            nr_samples: field(9)?,
            flags: field(10)?,
        };
        let id = args.handle;
        if id == 0 || self.resources.contains_key(&id) || self.resources_3d.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        if !self.virgl()?.create_resource(args) {
            return Err(ERR_INVALID_PARAMETER);
        }
        let resource = Resource3d { width: args.width, height: args.height, format: args.format, shadow: None };
        self.resources_3d.insert(id, resource);
        nodata()
    }

    fn unref_3d(&mut self, request: &[u8]) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        self.resources_3d.remove(&id);
        self.virgl()?.unref(id);
        self.hide(Some(id));
        nodata()
    }

    /// The backing goes to virglrenderer as host addresses of guest RAM.
    fn attach_3d(&mut self, request: &[u8], dma: &Dma) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        let pieces = backing_entries(request)?
            .into_iter()
            .map(|(address, length)| Some((dma.host(address, length as usize)? as usize, length as usize)))
            .collect::<Option<Vec<_>>>()
            .ok_or(ERR_UNSPEC)?;
        if !self.virgl()?.attach_backing(id, pieces) {
            return Err(ERR_UNSPEC);
        }
        nodata()
    }

    fn detach_3d(&mut self, request: &[u8]) -> Answer {
        let id = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)?;
        self.virgl()?.detach_backing(id);
        nodata()
    }

    fn transfer_3d(&mut self, request: &[u8], to_host: bool) -> Answer {
        let field = |at| u32_at(request, HEADER + at).ok_or(ERR_INVALID_PARAMETER);
        let area = Box3 {
            x: field(0)?,
            y: field(4)?,
            z: field(8)?,
            width: field(12)?,
            height: field(16)?,
            depth: field(20)?,
        };
        let offset = u64_at(request, HEADER + 24).ok_or(ERR_INVALID_PARAMETER)?;
        let (id, level, stride, layer_stride) = (field(32)?, field(36)?, field(40)?, field(44)?);
        if !self.resources_3d.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        self.fresh = None;
        let virgl = self.virgl()?;
        if !virgl.transfer(to_host, id, context_id(request), level, stride, layer_stride, area, offset) {
            return Err(ERR_INVALID_PARAMETER);
        }
        nodata()
    }

    fn submit(&mut self, request: &[u8]) -> Answer {
        let size = u32_at(request, HEADER).ok_or(ERR_INVALID_PARAMETER)? as usize;
        let stream = request.get(HEADER + 8..HEADER + 8 + size).ok_or(ERR_INVALID_PARAMETER)?;
        let commands = stream.as_chunks::<4>().0.iter().map(|word| u32::from_le_bytes(*word)).collect();
        self.fresh = None;
        self.virgl()?.submit(context_id(request), commands);
        nodata()
    }

    /// Has `area` of a shown 3D resource's shadow brought up to date from the host GPU, on
    /// the renderer thread; nothing for 2D resources, whose pixels are already here.
    fn read_back(&self, id: u32, area: Rect) {
        let (Some(virgl), Some(resource)) = (&self.virgl, self.resources_3d.get(&id)) else {
            return;
        };
        let Some(shadow) = &resource.shadow else {
            return;
        };
        let box3 = Box3 { x: area.x, y: area.y, z: 0, width: area.width, height: area.height, depth: 1 };
        // BGRA and BGRX, what Mesa scans out, need nothing more.
        let order = byte_order(resource.format).filter(|order| *order != [0, 1, 2, 3]);
        virgl.read(id, resource.width, box3, shadow.clone(), order);
    }

    /// With 3D, a fenced request waits for the host GPU: a fence goes after the work it
    /// queued, and its answer is held until `retire`. Errors are answered at once.
    fn fence(&self, request: &[u8], answer: &[u8]) -> Option<u32> {
        let virgl = self.virgl.as_ref()?;
        let fenced = u32_at(request, 4)? & FLAG_FENCE != 0 && u32_at(answer, 0)? < ERR_UNSPEC;
        // virglrenderer counts fences in 32 bits; Linux's ids grow from 1.
        let fence = u64_at(request, 8)? as u32;
        fenced.then(|| {
            virgl.create_fence(fence);
            fence
        })
    }

    /// Answers the requests held for fences up to `signalled`.
    fn retire(&mut self, signalled: u32, queues: &mut Queues) {
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.fenced)
            .into_iter()
            .partition(|(fence, ..)| signalled.wrapping_sub(*fence) < 1 << 31);
        self.fenced = waiting;
        for (_, chain, answer, held) in done {
            crate::stats::finish(crate::stats::Key::Cost("gpu fence wait"), held);
            queues.answer(CONTROL, &chain, &answer);
        }
    }

    /// A cursor queue command: a new pointer image, or only its position.
    fn cursor(&mut self, request: &[u8]) {
        let field = |at| u32_at(request, HEADER + at);
        let (Some(kind), Some(x), Some(y), Some(id)) = (u32_at(request, 0), field(4), field(8), field(16)) else {
            return;
        };
        if kind != UPDATE_CURSOR && kind != MOVE_CURSOR {
            return;
        }
        let mut output = lock(&self.output);
        output.cursor_position = (x, y);
        if kind == MOVE_CURSOR {
            return;
        }
        let hotspot = (field(20).unwrap_or(0), field(24).unwrap_or(0));
        // Resource 0 hides the pointer; an unknown or oversized one too.
        let image = match (self.resources.get(&id), &self.virgl) {
            (Some(resource), _) => Some((resource.width, resource.height, lock(&resource.pixels).clone())),
            (None, Some(virgl)) if self.resources_3d.contains_key(&id) => virgl.cursor(id),
            _ => None,
        };
        output.cursor = image
            .filter(|&(width, height, _)| width <= MAX_CURSOR && height <= MAX_CURSOR)
            .map(|(width, height, pixels)| Arc::new(Cursor { width, height, hotspot, pixels }));
        output.cursor_serial += 1;
        output.changed();
    }
}

impl VirtioDevice for Gpu {
    fn device_type(&self) -> u16 {
        DEVICE_TYPE
    }

    fn features(&self) -> u64 {
        if self.virgl.is_some() { FEATURE_EDID | FEATURE_VIRGL } else { FEATURE_EDID }
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn config(&self) -> Vec<u8> {
        // Events to read, events to clear, scanouts, capability sets.
        let capsets = self.virgl.as_ref().map_or(0, |virgl| virgl.capsets().len() as u32);
        [self.events, 0, 1, capsets].iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    fn write_config(&mut self, offset: usize, data: &[u8]) {
        if offset == 4 && data.len() == 4 {
            self.events &= !u32::from_le_bytes(data.try_into().expect("4 bytes"));
        }
    }

    fn notify(&mut self, queue: usize, queues: &mut Queues) {
        while let Some(chain) = queues.pop(queue) {
            let request = queues.read(&chain);
            match queue {
                CONTROL => {
                    let answer = self.control(&request, &queues.dma);
                    match self.fence(&request, &answer) {
                        Some(fence) => self.fenced.push((fence, chain, answer, crate::stats::start())),
                        None => queues.answer(queue, &chain, &answer),
                    }
                }
                CURSOR => {
                    self.cursor(&request);
                    queues.push(queue, &chain, 0);
                }
                _ => queues.push(queue, &chain, 0),
            }
        }
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.used = 0;
        self.events = 0;
        if let Some(virgl) = &self.virgl {
            virgl.reset();
        }
        self.resources_3d.clear();
        self.fenced.clear();
        self.shown = None;
        let mut output = lock(&self.output);
        output.scanout = None;
        output.damage = None;
        output.cursor = None;
        output.frame += 1;
        output.cursor_serial += 1;
        output.changed();
    }
}

/// One picture of the scanout, as `Display::update` left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Changes when the picture does.
    pub serial: u64,
}

/// The window's handle on the GPU: the picture, the pointer, and the display size.
#[derive(Clone)]
pub struct Display {
    output: Arc<Mutex<Output>>,
    gpu: Arc<Mutex<Virtio<Gpu>>>,
    doorbell: Doorbell,
    acceleration: Option<std::result::Result<(), String>>,
}

impl Display {
    /// Whether 3D acceleration runs: none when not asked for, else why it could not start.
    pub fn acceleration(&self) -> Option<std::result::Result<(), String>> {
        self.acceleration.clone()
    }

    /// Whether the guest shows something through the GPU (else the bochs side shows).
    pub fn active(&self) -> bool {
        lock(&self.output).scanout.is_some()
    }

    /// Brings `frame` (BGRA, opaque, `width * height * 4`) up to date with the scanout,
    /// copying only what changed since the last call. None while nothing is shown.
    pub fn update(&self, frame: &mut Vec<u8>) -> Option<Frame> {
        let (scanout, damage, serial) = {
            let mut output = lock(&self.output);
            let scanout = output.scanout.clone()?;
            (scanout, output.damage.take(), output.frame)
        };
        let Rect { width, height, .. } = scanout.rect;
        let size = width as usize * height as usize * 4;
        let damage = if frame.len() == size {
            damage
        } else {
            frame.clear();
            frame.resize(size, 0);
            Some(Rect { x: 0, y: 0, width, height })
        };
        if let Some(damage) = damage {
            let pixels = lock(&scanout.pixels);
            let stride = scanout.stride as usize * 4;
            let row = damage.width as usize * 4;
            for line in damage.y as usize..(damage.y + damage.height) as usize {
                let source = (scanout.rect.y as usize + line) * stride + (scanout.rect.x + damage.x) as usize * 4;
                let target = (line * width as usize + damage.x as usize) * 4;
                let out = &mut frame[target..target + row];
                out.copy_from_slice(&pixels[source..source + row]);
                // The fourth byte is padding in BGRX: make the picture opaque.
                for pixel in out.as_chunks_mut::<4>().0 {
                    pixel[3] = 0xFF;
                }
            }
        }
        Some(Frame { width, height, serial })
    }

    /// The pointer image (none while hidden), and a number that changes with it.
    pub fn cursor(&self) -> (u64, Option<Arc<Cursor>>) {
        let output = lock(&self.output);
        (output.cursor_serial, output.cursor.clone())
    }

    /// Where the guest last put its pointer.
    pub fn cursor_position(&self) -> (u32, u32) {
        lock(&self.output).cursor_position
    }

    /// The display size offered to the guest.
    pub fn size(&self) -> (u32, u32) {
        lock(&self.output).size
    }

    /// Offers the guest a display of `width` x `height`, as a monitor hotplug: Linux reads
    /// the new preferred mode and the desktop follows.
    pub fn request_size(&self, width: u32, height: u32) {
        let size = clamp_size((width, height));
        // The window asks at each tick: leave the processor's lock alone when nothing changes.
        if self.size() == size {
            return;
        }
        let mut gpu = lock(&self.gpu);
        {
            let mut output = lock(&self.output);
            if output.size == size {
                return;
            }
            output.size = size;
        }
        gpu.device().events |= EVENT_DISPLAY;
        gpu.config_changed();
        drop(gpu);
        self.doorbell.ring();
    }

    /// Calls `listener` at each change of the picture or pointer, from the processor's
    /// thread: it should only wake the window.
    pub fn on_change(&self, listener: impl Fn() + Send + 'static) {
        lock(&self.output).listener = Some(Box::new(listener));
    }
}

fn clamp_size((width, height): (u32, u32)) -> (u32, u32) {
    (width.clamp(MIN_SIZE.0, MAX_SIZE.0), height.clamp(MIN_SIZE.1, MAX_SIZE.1))
}

/// The bochs-display video BIOS, its PCI data structure naming this card: SeaBIOS runs a
/// ROM only on the device it names. The last byte, the checksum, makes up for the change.
fn rename_rom(mut rom: Vec<u8>) -> Vec<u8> {
    let Some(pointer) = rom.get(0x18..0x1A).map(|bytes| usize::from(u16::from_le_bytes([bytes[0], bytes[1]]))) else {
        return rom;
    };
    let size = rom.get(2).map_or(0, |&blocks| usize::from(blocks) * 512).min(rom.len());
    if size == 0 || rom.get(pointer..pointer + 4) != Some(b"PCIR".as_slice()) || pointer + 8 > size {
        return rom;
    }
    let sum = |bytes: &[u8]| bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    let before = sum(&rom[pointer + 4..pointer + 8]);
    rom[pointer + 4..pointer + 6].copy_from_slice(&super::VENDOR.to_le_bytes());
    rom[pointer + 6..pointer + 8].copy_from_slice(&(super::DEVICE_BASE + DEVICE_TYPE).to_le_bytes());
    let after = sum(&rom[pointer + 4..pointer + 8]);
    rom[size - 1] = rom[size - 1].wrapping_add(before).wrapping_sub(after);
    rom
}

/// The bochs-display registers and framebuffer, and the virtio interface, on one function.
struct VirtioVga {
    bochs: BochsDisplay,
    virtio: Pci<Gpu>,
}

impl PciDevice for VirtioVga {
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        if bar == usize::from(BAR) {
            self.virtio.bar_read(bar, offset, data);
        } else {
            self.bochs.bar_read(bar, offset, data);
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        if bar == usize::from(BAR) {
            self.virtio.bar_write(bar, offset, data);
        } else {
            self.bochs.bar_write(bar, offset, data);
        }
    }

    fn config_write(&mut self, offset: u8, value: u8) {
        self.virtio.config_write(offset, value);
    }
}

/// Answers fenced requests as the renderer reports fences, from its own thread: the
/// renderer must not wait for the device, which waits for it.
fn retire_fences(gpu: Weak<Mutex<Virtio<Gpu>>>, signalled: Receiver<u32>, doorbell: Doorbell) {
    let spawned = std::thread::Builder::new().name("virtualmachine-virgl-fences".into()).spawn(move || {
        while let Ok(fence) = signalled.recv() {
            // Fences signal in order: the latest covers those before.
            let fence = signalled.try_iter().last().unwrap_or(fence);
            let Some(gpu) = gpu.upgrade() else {
                return;
            };
            lock(&gpu).with(|device, queues| device.retire(fence, queues));
            doorbell.ring();
        }
    });
    // Without the thread, fenced requests would never be answered: better to know now.
    spawned.expect("the fence thread starts");
}

/// The card as PCI function 0 of `slot` (VGA class): its bochs side's handle, for the
/// firmware's picture, and the GPU's, whose display starts at `resolution`. With `virgl`,
/// it renders 3D through virglrenderer when the library starts.
pub fn virtio_vga(
    slot: u8,
    video_bios: Option<Vec<u8>>,
    resolution: (u32, u32),
    virgl: bool,
    dma: Dma,
    interrupts: Interrupts,
    doorbell: Doorbell,
) -> Result<(Function, Screen, Display)> {
    let (bochs, screen) = BochsDisplay::new(video_bios.is_some(), resolution)?;
    let output = Arc::new(Mutex::new(Output {
        size: clamp_size(resolution),
        ..Output::default()
    }));
    let (fences, signalled) = mpsc::channel();
    let started = virgl.then(|| {
        Virgl::start(move |fence| {
            let _ = fences.send(fence);
        })
    });
    let acceleration = started.as_ref().map(|started| started.as_ref().map(|_| ()).map_err(Clone::clone));
    let renderer = started.and_then(std::result::Result::ok);
    let accelerated = renderer.is_some();
    let gpu = Arc::new(Mutex::new(Virtio::new(Gpu::new(output.clone(), renderer), dma, interrupts)));
    if accelerated {
        retire_fences(Arc::downgrade(&gpu), signalled, doorbell.clone());
    }
    let function = Virtio::<Gpu>::transport(slot, 0x03_00_00, DEVICE_TYPE);
    let function = BochsDisplay::add_bars(function, &screen, video_bios.map(rename_rom)).with_device(VirtioVga {
        bochs,
        virtio: Pci(gpu.clone()),
    });
    Ok((function, screen, Display { output, gpu, doorbell, acceleration }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::queue::tests::ram;

    fn request(kind: u32, fields: &[u32]) -> Vec<u8> {
        let mut bytes = header(kind, &[]);
        bytes[4..8].copy_from_slice(&FLAG_FENCE.to_le_bytes());
        bytes[8..16].copy_from_slice(&7u64.to_le_bytes());
        bytes.extend(fields.iter().flat_map(|field| field.to_le_bytes()));
        bytes
    }

    fn gpu() -> (Gpu, Arc<Mutex<Output>>) {
        let output = Arc::new(Mutex::new(Output { size: (1280, 800), ..Output::default() }));
        (Gpu::new(output.clone(), None), output)
    }

    #[test]
    fn display_info_and_edid_offer_the_requested_size() {
        let (_memory, dma) = ram();
        let (mut gpu, _) = gpu();
        let answer = gpu.control(&request(GET_DISPLAY_INFO, &[]), &dma);
        assert_eq!(u32_at(&answer, 0), Some(OK_DISPLAY_INFO));
        assert_eq!(u64_at(&answer, 8), Some(7)); // The fence comes back.
        assert_eq!((u32_at(&answer, HEADER + 8), u32_at(&answer, HEADER + 12)), (Some(1280), Some(800)));
        assert_eq!(u32_at(&answer, HEADER + 16), Some(1));
        let answer = gpu.control(&request(GET_EDID, &[0, 0]), &dma);
        assert_eq!(u32_at(&answer, 0), Some(OK_EDID));
        assert_eq!(u32_at(&answer, HEADER), Some(128));
        assert_eq!(&answer[HEADER + 8..HEADER + 16], &[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
    }

    #[test]
    fn draws_transfers_and_flushes_the_damage() {
        let (_memory, dma) = ram();
        let (mut gpu, output) = gpu();
        let ok = |answer: Vec<u8>| assert_eq!(u32_at(&answer, 0), Some(OK_NODATA));
        // A 4x2 XRGB resource backed by two scattered pieces of guest memory.
        ok(gpu.control(&request(RESOURCE_CREATE_2D, &[5, 2, 4, 2]), &dma));
        let mut attach = request(RESOURCE_ATTACH_BACKING, &[5, 2]);
        for (address, length) in [(0x8000u64, 20u32), (0x9000, 12)] {
            attach.extend(address.to_le_bytes());
            attach.extend(length.to_le_bytes());
            attach.extend(0u32.to_le_bytes());
        }
        ok(gpu.control(&attach, &dma));
        let guest: Vec<u8> = (0..32).collect();
        dma.write(0x8000, &guest[..20]);
        dma.write(0x9000, &guest[20..]);
        ok(gpu.control(&request(SET_SCANOUT, &[0, 0, 4, 2, 0, 5]), &dma));
        let display = |output: &Arc<Mutex<Output>>| lock(output).damage;
        assert_eq!(display(&output), Some(Rect { x: 0, y: 0, width: 4, height: 2 }));
        lock(&output).damage = None;
        // Line 1, pixels 1 and 2: offset is where they sit in the guest's copy.
        let mut transfer = request(TRANSFER_TO_HOST_2D, &[1, 1, 2, 1]);
        transfer.extend((16u64 + 4).to_le_bytes());
        transfer.extend(5u32.to_le_bytes());
        transfer.extend(0u32.to_le_bytes());
        ok(gpu.control(&transfer, &dma));
        ok(gpu.control(&request(RESOURCE_FLUSH, &[1, 1, 2, 1, 5, 0]), &dma));
        assert_eq!(display(&output), Some(Rect { x: 1, y: 1, width: 2, height: 1 }));
        let pixels = lock(&lock(&output).scanout.as_ref().unwrap().pixels).clone();
        assert_eq!(&pixels[20..28], &guest[20..28]);
        assert_eq!(&pixels[0..4], &[0, 0, 0, 0]); // Not transferred.
        // Unknown resources and formats are refused.
        let answer = gpu.control(&request(RESOURCE_FLUSH, &[0, 0, 1, 1, 9, 0]), &dma);
        assert_eq!(u32_at(&answer, 0), Some(ERR_INVALID_RESOURCE_ID));
        let answer = gpu.control(&request(RESOURCE_CREATE_2D, &[6, 999, 4, 4]), &dma);
        assert_eq!(u32_at(&answer, 0), Some(ERR_INVALID_PARAMETER));
        // Turning the scanout off.
        ok(gpu.control(&request(SET_SCANOUT, &[0, 0, 0, 0, 0, 0]), &dma));
        assert!(lock(&output).scanout.is_none());
    }

    #[test]
    fn cursor_updates_carry_image_and_hotspot() {
        let (_memory, dma) = ram();
        let (mut gpu, output) = gpu();
        gpu.control(&request(RESOURCE_CREATE_2D, &[3, 1, 64, 64]), &dma);
        // Position (10, 20) on scanout 0, resource 3, hotspot (4, 5).
        gpu.cursor(&request(UPDATE_CURSOR, &[0, 10, 20, 0, 3, 4, 5, 0]));
        let cursor = lock(&output).cursor.clone().expect("a cursor");
        assert_eq!((cursor.width, cursor.hotspot, cursor.pixels.len()), (64, (4, 5), 64 * 64 * 4));
        gpu.cursor(&request(MOVE_CURSOR, &[0, 30, 40, 0, 0, 0, 0, 0]));
        assert_eq!(lock(&output).cursor_position, (30, 40));
        assert!(lock(&output).cursor.is_some());
        gpu.cursor(&request(UPDATE_CURSOR, &[0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(lock(&output).cursor.is_none());
    }

    #[test]
    fn the_video_bios_names_the_card() {
        let mut rom = vec![0u8; 1024];
        rom[0..3].copy_from_slice(&[0x55, 0xAA, 2]);
        rom[0x18] = 0x40;
        rom[0x40..0x48].copy_from_slice(b"PCIR\x34\x12\x11\x11");
        let sum = rom.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        rom[1023] = 0u8.wrapping_sub(sum);
        let rom = rename_rom(rom);
        assert_eq!(&rom[0x44..0x48], &[0xF4, 0x1A, 0x50, 0x10]);
        assert_eq!(rom.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)), 0);
    }
}
