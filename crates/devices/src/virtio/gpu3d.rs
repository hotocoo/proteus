//! virtio-gpu's 3D commands, handed to a host renderer (gfxstream, behind the `Renderer` trait).
//!
//! The device decodes and checks what the guest sent; the renderer does the work. Memory the
//! renderer allocates for a mappable blob joins the guest's address space through a `BlobMapper`,
//! inside the device's host-visible shared-memory window, without being copied.
//!
//! A fenced command is not answered when it is decoded but when the renderer says the work it
//! stands for is done: the guest treats the answer as the fence signalling.

use std::collections::HashMap;
use std::io::Read;
use std::ptr::NonNull;

use virtio_bindings::virtio_gpu::{
    VIRTIO_GPU_FLAG_FENCE, VIRTIO_GPU_FLAG_INFO_RING_IDX,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE as CMD_CTX_ATTACH,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_CTX_CREATE as CMD_CTX_CREATE,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_CTX_DESTROY as CMD_CTX_DESTROY,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE as CMD_CTX_DETACH,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_GET_CAPSET as CMD_GET_CAPSET,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_GET_CAPSET_INFO as CMD_GET_CAPSET_INFO,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING as CMD_ATTACH_BACKING,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_CREATE_2D as CMD_CREATE_2D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_CREATE_3D as CMD_CREATE_3D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB as CMD_CREATE_BLOB,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING as CMD_DETACH_BACKING,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_FLUSH as CMD_FLUSH,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB as CMD_MAP_BLOB,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB as CMD_UNMAP_BLOB,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_RESOURCE_UNREF as CMD_UNREF,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_SET_SCANOUT as CMD_SET_SCANOUT,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_SET_SCANOUT_BLOB as CMD_SET_SCANOUT_BLOB,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_SUBMIT_3D as CMD_SUBMIT_3D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D as CMD_TRANSFER_FROM_3D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D as CMD_TRANSFER_2D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D as CMD_TRANSFER_TO_3D,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER as RESP_ERR_INVALID_PARAMETER,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID as RESP_ERR_INVALID_RESOURCE_ID,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID as RESP_ERR_INVALID_SCANOUT_ID,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY as RESP_ERR_OUT_OF_MEMORY,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_ERR_UNSPEC as RESP_ERR_UNSPEC,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_OK_CAPSET as RESP_OK_CAPSET,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_OK_CAPSET_INFO as RESP_OK_CAPSET_INFO,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_OK_MAP_INFO as RESP_OK_MAP_INFO,
    virtio_gpu_ctrl_type_VIRTIO_GPU_RESP_OK_NODATA as RESP_OK_NODATA,
};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

use super::gpu::{Body, MAX_BACKING_ENTRIES, MAX_DIMENSION, SCANOUTS};
use crate::copy;

/// Gallium's 2D texture target and render-target bind flag: what a 2D resource is to a 3D renderer.
/// Gallium's `PIPE_BUFFER` texture target: a plain run of bytes, not an image.
const PIPE_BUFFER: u32 = 0;
const PIPE_TEXTURE_2D: u32 = 2;
const PIPE_BIND_RENDER_TARGET: u32 = 1 << 1;
/// Limits on what a guest can make the device do in one command.
const MAX_SUBMIT: u32 = 16 << 20;
const MAX_IN_FENCES: u32 = 64;
const DEBUG_NAME_LEN: usize = 64;
/// Bytes per pixel of every format a scanout can have.
const BYTES_PER_PIXEL: u32 = 4;
/// Most texels in one texture (width x height x depth x layers): each side alone is held to
/// `MAX_DIMENSION`, but their product would let one request ask the renderer for terabytes.
const MAX_TEXELS: u64 = 1 << 30;
/// Most bytes in one buffer resource, and in one blob.
const MAX_BUFFER_BYTES: u32 = 1 << 30;
const MAX_BLOB_BYTES: u64 = 4 << 30;
/// Most resources alive at once; far above what Android keeps, so only a runaway guest meets it.
const MAX_LIVE_RESOURCES: usize = 1 << 16;
/// Most rendering contexts alive at once. Each process that draws holds one or two, so a phone
/// has a few hundred; the renderer keeps state for every one, and nothing else bounds them.
const MAX_CONTEXTS: usize = 4096;
/// Most bytes the renderer may hold for all resources together. The per-resource limits above
/// still let a guest keep thousands of large ones, and every renderer allocation is host memory
/// outside the guest's: the total is held to the size of a large guest.
const MAX_LIVE_BYTES: u64 = 8 << 30;
/// How often the time spent reading frames back from the renderer is logged.
const READBACK_REPORT_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);

/// The fence timeline a fenced command belongs to: its context and ring when the guest asked for
/// per-ring fences, one global timeline otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Timeline {
    pub ctx: u32,
    pub ring: Option<u8>,
}

/// A fence, as the guest asked for it and as the renderer reports it done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fence {
    pub id: u64,
    pub timeline: Timeline,
}

impl Fence {
    /// The fence a command's header asks for, if it asks for one.
    pub fn of(header: &Header) -> Option<Self> {
        if header.flags & VIRTIO_GPU_FLAG_FENCE == 0 {
            return None;
        }
        let ring = (header.flags & VIRTIO_GPU_FLAG_INFO_RING_IDX != 0).then_some(header.ring);
        let timeline = match ring {
            Some(ring) => Timeline {
                ctx: header.ctx,
                ring: Some(ring),
            },
            None => Timeline { ctx: 0, ring: None },
        };
        Some(Self {
            id: header.fence,
            timeline,
        })
    }
}

/// Where the renderer reports finished fences. Called on any thread.
pub type FenceDone = Box<dyn Fn(Fence) + Send + Sync>;

/// The fields of a command header the 3D path uses.
#[derive(Clone, Copy, Debug, Default)]
pub struct Header {
    pub kind: u32,
    pub flags: u32,
    pub fence: u64,
    pub ctx: u32,
    pub ring: u8,
}

/// `VIRTIO_GPU_CMD_RESOURCE_CREATE_3D`'s parameters, which are Gallium's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Create3d {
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

/// A transfer between a resource and its guest backing (or, reading, a host buffer).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transfer {
    pub ctx: u32,
    pub resource: u32,
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub offset: u64,
}

/// `VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB`'s parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blob {
    pub ctx: u32,
    pub resource: u32,
    pub mem: u32,
    pub flags: u32,
    pub id: u64,
    pub size: u64,
}

/// A run of guest memory as the host sees it: address in this process, and length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostRange {
    pub addr: usize,
    pub len: usize,
}

/// Host memory a renderer handed out for a blob, to map into the guest.
#[derive(Clone, Copy, Debug)]
pub struct Mapping {
    pub host: NonNull<u8>,
    pub len: u64,
    /// One of `VIRTIO_GPU_MAP_CACHE_*`: how the guest should map it.
    pub map_info: u32,
}

/// A host renderer. Errors are text for the log; the guest gets a generic error answer. Renderers
/// need not be `Send` (gfxstream's is not), so the device makes its one on its worker thread, through
/// a `RendererFactory`.
pub trait Renderer {
    /// The capability set at `index`: id, highest version, size in bytes.
    fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)>;
    fn capset(&self, id: u32, version: u32) -> Result<Vec<u8>, String>;
    fn context_create(&mut self, ctx: u32, init: u32, name: &[u8]) -> Result<(), String>;
    fn context_destroy(&mut self, ctx: u32) -> Result<(), String>;
    fn context_attach(&mut self, ctx: u32, resource: u32) -> Result<(), String>;
    fn context_detach(&mut self, ctx: u32, resource: u32) -> Result<(), String>;
    fn resource_create_3d(&mut self, resource: u32, create: Create3d) -> Result<(), String>;
    fn attach_backing(&mut self, resource: u32, backing: Vec<HostRange>) -> Result<(), String>;
    fn detach_backing(&mut self, resource: u32) -> Result<(), String>;
    fn resource_unref(&mut self, resource: u32) -> Result<(), String>;
    fn transfer_write(&mut self, transfer: Transfer) -> Result<(), String>;
    /// Reads into the resource's guest backing, or into `into` when given.
    fn transfer_read(&mut self, transfer: Transfer, into: Option<&mut [u8]>) -> Result<(), String>;
    fn submit(&mut self, ctx: u32, commands: &mut [u8], fences: &[u64]) -> Result<(), String>;
    fn create_blob(&mut self, blob: Blob, backing: Option<Vec<HostRange>>) -> Result<(), String>;
    fn map_blob(&mut self, resource: u32) -> Result<Mapping, String>;
    fn unmap_blob(&mut self, resource: u32) -> Result<(), String>;
    /// Reports `fence` through `FenceDone` once the work submitted before it is done.
    fn create_fence(&mut self, fence: Fence) -> Result<(), String>;
}

/// Makes the renderer, on the thread that will use it, given where to report finished fences.
pub type RendererFactory =
    Box<dyn Fn(FenceDone) -> Result<Box<dyn Renderer>, String> + Send + Sync>;

/// Puts renderer memory into the guest's shared-memory window, `offset` bytes into it.
pub trait BlobMapper: Send + Sync {
    /// # Safety
    /// `host..host + len` stays valid and unmoved until `unmap` with the same offset and length.
    unsafe fn map(&self, offset: u64, host: NonNull<u8>, len: u64) -> Result<(), String>;
    fn unmap(&self, offset: u64, len: u64) -> Result<(), String>;
}

/// What a 3D command answers with, besides OK or an error.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    NoData,
    CapsetInfo {
        id: u32,
        version: u32,
        size: u32,
    },
    Capset(Vec<u8>),
    MapInfo(u32),
    /// The scanout's resource flushed: the shown rectangle's pixels, to present.
    Frame {
        width: u32,
        height: u32,
        format: u32,
        pixels: Vec<u8>,
    },
}

impl Answer {
    /// The response type and body for the guest.
    pub fn response(&self) -> (u32, Vec<u8>) {
        let words = |values: &[u32]| values.iter().flat_map(|v| v.to_le_bytes()).collect();
        match self {
            Self::NoData | Self::Frame { .. } => (RESP_OK_NODATA, Vec::new()),
            Self::CapsetInfo { id, version, size } => {
                (RESP_OK_CAPSET_INFO, words(&[*id, *version, *size, 0]))
            }
            Self::Capset(bytes) => (RESP_OK_CAPSET, bytes.clone()),
            Self::MapInfo(info) => (RESP_OK_MAP_INFO, words(&[*info, 0])),
        }
    }
}

/// A shown resource: which one, and the rectangle of it the scanout shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scanout {
    resource: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    format: u32,
}

/// The 3D side of the display's state.
pub struct Gpu3d {
    renderer: Box<dyn Renderer>,
    mapper: std::sync::Arc<dyn BlobMapper>,
    /// Size of the shared-memory window blobs are mapped into.
    window: u64,
    /// Host page size: blob mappings must be whole pages.
    page: u64,
    /// Blobs mapped into the window: resource, offset, length.
    mapped: HashMap<u32, (u64, u64)>,
    /// Formats of 2D-created resources, for presenting them.
    formats: HashMap<u32, (u32, u32, u32)>,
    /// Every resource the guest made and has not let go of, with the bytes charged for it:
    /// holds their number and their total.
    live: HashMap<u32, u64>,
    /// Bytes charged across `live`, kept in step with it.
    live_bytes: u64,
    /// The contexts the guest made and has not destroyed.
    contexts: std::collections::HashSet<u32>,
    scanout: Option<Scanout>,
    /// Frames read back since `since`, and the time the reads took.
    readback: (u32, std::time::Duration, std::time::Instant),
    /// A presented frame's pixel buffer, kept to read the next one into.
    spare: Vec<u8>,
    /// The last submission's commands, kept to read the next one into.
    commands: Vec<u8>,
    /// The last submission's fence ids, kept to read the next one into.
    fences: Vec<u64>,
    /// Guest backing entries, reused between commands.
    entries: Vec<(u64, u32)>,
    /// The scanout flushed and not yet read back. It is read after the flush is answered, so
    /// the guest gets on with its next frame meanwhile; nothing the guest sends after the flush
    /// runs before the read, so the frame cannot change under it.
    due: Option<Scanout>,
}

fn renderer_failed(what: &str) -> impl Fn(String) -> u32 + '_ {
    move |why| {
        log::debug!("{}", copy::gpu_renderer_refused(what, &why));
        RESP_ERR_UNSPEC
    }
}

/// The guest's memory entries, as host ranges. Every entry has to lie in one region of guest memory.
fn host_ranges(mem: &GuestMemoryMmap, entries: &[(u64, u32)]) -> Result<Vec<HostRange>, u32> {
    entries
        .iter()
        .map(|&(addr, len)| {
            // Both ends have to be in guest memory, and contiguous on the host: one region.
            let start = GuestAddress(addr);
            let last = addr
                .checked_add(u64::from(len).saturating_sub(1))
                .map(GuestAddress)
                .ok_or(RESP_ERR_INVALID_PARAMETER)?;
            let first = mem
                .get_host_address(start)
                .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
            let end = mem
                .get_host_address(last)
                .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
            let span = (end as usize).wrapping_sub(first as usize);
            if len == 0 || span != len as usize - 1 {
                return Err(RESP_ERR_INVALID_PARAMETER);
            }
            Ok(HostRange {
                addr: first as usize,
                len: len as usize,
            })
        })
        .collect()
}

fn read_entries(
    body: &mut Body<'_, impl Read>,
    count: u32,
    entries: &mut Vec<(u64, u32)>,
) -> Result<(), u32> {
    if count > MAX_BACKING_ENTRIES {
        return Err(RESP_ERR_INVALID_PARAMETER);
    }
    entries.clear();
    for _ in 0..count {
        let (addr, len, _padding) = (body.u64()?, body.u32()?, body.u32()?);
        entries.push((addr, len));
    }
    Ok(())
}

impl Gpu3d {
    pub fn new(
        renderer: Box<dyn Renderer>,
        mapper: std::sync::Arc<dyn BlobMapper>,
        window: u64,
        page: u64,
    ) -> Self {
        Self {
            renderer,
            mapper,
            window,
            page,
            mapped: HashMap::new(),
            formats: HashMap::new(),
            live: HashMap::new(),
            live_bytes: 0,
            contexts: std::collections::HashSet::new(),
            scanout: None,
            readback: (0, std::time::Duration::ZERO, std::time::Instant::now()),
            spare: Vec::new(),
            commands: Vec::new(),
            fences: Vec::new(),
            entries: Vec::new(),
            due: None,
        }
    }

    /// Asks the renderer to report `fence` when the work before it is done.
    pub fn fence(&mut self, fence: Fence) -> Result<(), String> {
        self.renderer.create_fence(fence)
    }

    /// Carries out one command. Returns the error response code if the guest got something wrong
    /// or the renderer refused.
    pub fn execute(
        &mut self,
        mem: &GuestMemoryMmap,
        header: &Header,
        body: &mut impl Read,
    ) -> Result<Answer, u32> {
        let mut body = Body(body);
        let ctx = header.ctx;
        match header.kind {
            CMD_GET_CAPSET_INFO => {
                let index = body.u32()?;
                let (id, version, size) = self
                    .renderer
                    .capset_info(index)
                    .ok_or(RESP_ERR_INVALID_PARAMETER)?;
                Ok(Answer::CapsetInfo { id, version, size })
            }
            CMD_GET_CAPSET => {
                let (id, version) = (body.u32()?, body.u32()?);
                let caps = self.renderer.capset(id, version);
                Ok(Answer::Capset(caps.map_err(renderer_failed("capset"))?))
            }
            CMD_CTX_CREATE => {
                let (len, init) = (body.u32()?, body.u32()?);
                let name = body.bytes(DEBUG_NAME_LEN)?;
                let len = (len as usize).min(DEBUG_NAME_LEN);
                if self.contexts.len() >= MAX_CONTEXTS && !self.contexts.contains(&ctx) {
                    log::warn!("{}", copy::gpu_too_many_contexts(ctx, self.contexts.len()));
                    return Err(RESP_ERR_OUT_OF_MEMORY);
                }
                let created = self.renderer.context_create(ctx, init, &name[..len]);
                created.map_err(renderer_failed("context"))?;
                self.contexts.insert(ctx);
                Ok(Answer::NoData)
            }
            CMD_CTX_DESTROY => {
                let destroyed = self.renderer.context_destroy(ctx);
                destroyed.map_err(renderer_failed("context"))?;
                self.contexts.remove(&ctx);
                Ok(Answer::NoData)
            }
            CMD_CTX_ATTACH | CMD_CTX_DETACH => {
                let resource = body.u32()?;
                let done = if header.kind == CMD_CTX_ATTACH {
                    self.renderer.context_attach(ctx, resource)
                } else {
                    self.renderer.context_detach(ctx, resource)
                };
                done.map_err(renderer_failed("context resource"))?;
                Ok(Answer::NoData)
            }
            CMD_CREATE_2D => {
                let (resource, format, width, height) =
                    (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let create = Create3d {
                    target: PIPE_TEXTURE_2D,
                    format,
                    bind: PIPE_BIND_RENDER_TARGET,
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    ..Create3d::default()
                };
                self.create_3d(resource, create)?;
                self.formats.insert(resource, (format, width, height));
                Ok(Answer::NoData)
            }
            CMD_CREATE_3D => {
                let resource = body.u32()?;
                let create = Create3d {
                    target: body.u32()?,
                    format: body.u32()?,
                    bind: body.u32()?,
                    width: body.u32()?,
                    height: body.u32()?,
                    depth: body.u32()?,
                    array_size: body.u32()?,
                    last_level: body.u32()?,
                    nr_samples: body.u32()?,
                    flags: body.u32()?,
                };
                self.create_3d(resource, create)
            }
            CMD_UNREF => {
                let resource = body.u32()?;
                // Still mapped means the guest can still reach the memory: keep the resource then.
                if let Some(&(offset, len)) = self.mapped.get(&resource) {
                    self.mapper
                        .unmap(offset, len)
                        .map_err(renderer_failed("unmap"))?;
                    self.mapped.remove(&resource);
                }
                self.formats.remove(&resource);
                if let Some(charged) = self.live.remove(&resource) {
                    self.live_bytes -= charged;
                }
                if self.scanout.is_some_and(|shown| shown.resource == resource) {
                    self.scanout = None;
                }
                let gone = self.renderer.resource_unref(resource);
                gone.map_err(renderer_failed("resource"))?;
                Ok(Answer::NoData)
            }
            CMD_ATTACH_BACKING => {
                let (resource, count) = (body.u32()?, body.u32()?);
                read_entries(&mut body, count, &mut self.entries)?;
                let backing = host_ranges(mem, &self.entries)?;
                let attached = self.renderer.attach_backing(resource, backing);
                attached.map_err(renderer_failed("backing"))?;
                Ok(Answer::NoData)
            }
            CMD_DETACH_BACKING => {
                let resource = body.u32()?;
                let detached = self.renderer.detach_backing(resource);
                detached.map_err(renderer_failed("backing"))?;
                Ok(Answer::NoData)
            }
            CMD_TRANSFER_2D => {
                let (x, y, width, height) = (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let (offset, resource) = (body.u64()?, body.u32()?);
                let transfer = Transfer {
                    resource,
                    x,
                    y,
                    width,
                    height,
                    depth: 1,
                    offset,
                    ..Transfer::default()
                };
                let written = self.renderer.transfer_write(transfer);
                written.map_err(renderer_failed("transfer"))?;
                Ok(Answer::NoData)
            }
            CMD_TRANSFER_TO_3D | CMD_TRANSFER_FROM_3D => {
                let (x, y, z) = (body.u32()?, body.u32()?, body.u32()?);
                let (width, height, depth) = (body.u32()?, body.u32()?, body.u32()?);
                let (offset, resource) = (body.u64()?, body.u32()?);
                let (level, stride, layer_stride) = (body.u32()?, body.u32()?, body.u32()?);
                let transfer = Transfer {
                    ctx,
                    resource,
                    x,
                    y,
                    z,
                    width,
                    height,
                    depth,
                    level,
                    stride,
                    layer_stride,
                    offset,
                };
                let done = if header.kind == CMD_TRANSFER_TO_3D {
                    self.renderer.transfer_write(transfer)
                } else {
                    self.renderer.transfer_read(transfer, None)
                };
                done.map_err(renderer_failed("transfer"))?;
                Ok(Answer::NoData)
            }
            CMD_SUBMIT_3D => {
                // The commands, then the ids of fences they wait for (`num_in_fences`, which older
                // drivers leave as zero padding). The command's own fence is not among them.
                let (size, waits) = (body.u32()?, body.u32()?);
                if size > MAX_SUBMIT || waits > MAX_IN_FENCES {
                    return Err(RESP_ERR_INVALID_PARAMETER);
                }
                // Read into one buffer kept between submissions: no allocation or zeroing per command.
                self.commands.clear();
                let read = (&mut *body.0)
                    .take(u64::from(size))
                    .read_to_end(&mut self.commands);
                if read.ok() != Some(size as usize) {
                    return Err(RESP_ERR_INVALID_PARAMETER);
                }
                self.fences.clear();
                for _ in 0..waits {
                    self.fences.push(body.u64()?);
                }
                let submitted = self.renderer.submit(ctx, &mut self.commands, &self.fences);
                submitted.map_err(renderer_failed("submit"))?;
                Ok(Answer::NoData)
            }
            CMD_CREATE_BLOB => {
                let (resource, mem_kind, flags, count) =
                    (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let (id, size) = (body.u64()?, body.u64()?);
                if size > MAX_BLOB_BYTES {
                    log::warn!("{}", copy::gpu_too_big("blob bytes", resource, size));
                    return Err(RESP_ERR_INVALID_PARAMETER);
                }
                self.admit(resource, size)?;
                read_entries(&mut body, count, &mut self.entries)?;
                let backing = if self.entries.is_empty() {
                    None
                } else {
                    Some(host_ranges(mem, &self.entries)?)
                };
                let blob = Blob {
                    ctx,
                    resource,
                    mem: mem_kind,
                    flags,
                    id,
                    size,
                };
                let created = self.renderer.create_blob(blob, backing);
                created.map_err(renderer_failed("blob"))?;
                self.charge(resource, size);
                Ok(Answer::NoData)
            }
            CMD_MAP_BLOB => {
                let (resource, _padding, offset) = (body.u32()?, body.u32()?, body.u64()?);
                self.map_blob(resource, offset)
            }
            CMD_UNMAP_BLOB => {
                let resource = body.u32()?;
                let &(offset, len) = self
                    .mapped
                    .get(&resource)
                    .ok_or(RESP_ERR_INVALID_RESOURCE_ID)?;
                // Forgotten only once the mapper let go, so a failed unmap can be retried.
                self.mapper
                    .unmap(offset, len)
                    .map_err(renderer_failed("unmap"))?;
                self.mapped.remove(&resource);
                let unmapped = self.renderer.unmap_blob(resource);
                unmapped.map_err(renderer_failed("unmap"))?;
                Ok(Answer::NoData)
            }
            CMD_SET_SCANOUT => {
                let (x, y, width, height) = (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let (scanout, resource) = (body.u32()?, body.u32()?);
                let (format, size) = self
                    .formats
                    .get(&resource)
                    .map_or((0, None), |&(format, w, h)| (format, Some((w, h))));
                self.set_scanout(scanout, resource, [x, y, width, height], format, size)
            }
            CMD_SET_SCANOUT_BLOB => {
                let (x, y, width, height) = (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let (scanout, resource) = (body.u32()?, body.u32()?);
                let (blob_width, blob_height, format) = (body.u32()?, body.u32()?, body.u32()?);
                let size = Some((blob_width, blob_height));
                self.set_scanout(scanout, resource, [x, y, width, height], format, size)
            }
            CMD_FLUSH => {
                let (_x, _y, _width, _height) =
                    (body.u32()?, body.u32()?, body.u32()?, body.u32()?);
                let resource = body.u32()?;
                self.flush(resource)
            }
            _ => Err(RESP_ERR_UNSPEC),
        }
    }

    fn create_3d(&mut self, resource: u32, create: Create3d) -> Result<Answer, u32> {
        if resource == 0 {
            return Err(RESP_ERR_INVALID_RESOURCE_ID);
        }
        // Textures are held to what a display can be; buffers (also made here) are sized in bytes.
        let too_big = |dimension: u32| dimension > MAX_DIMENSION;
        if (create.target != PIPE_BUFFER && too_big(create.width))
            || too_big(create.height)
            || too_big(create.depth)
            || too_big(create.array_size)
        {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let texels = [create.width, create.height, create.depth, create.array_size]
            .into_iter()
            .map(u64::from)
            // A buffer's width is not held to a display's, so the product can pass 64 bits.
            .fold(1u64, u64::saturating_mul);
        let (what, size, oversized) = if create.target == PIPE_BUFFER {
            (
                "buffer bytes",
                u64::from(create.width),
                create.width > MAX_BUFFER_BYTES,
            )
        } else {
            ("texels", texels, texels > MAX_TEXELS)
        };
        if oversized {
            log::warn!("{}", copy::gpu_too_big(what, resource, size));
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        // The renderer's texture costs about four bytes a texel, more with multisampling; the
        // charge estimates it, so the total is a guard, not exact accounting.
        let charge = if create.target == PIPE_BUFFER {
            u64::from(create.width)
        } else {
            texels
                .saturating_mul(u64::from(BYTES_PER_PIXEL))
                .saturating_mul(u64::from(create.nr_samples.max(1)))
        };
        self.admit(resource, charge)?;
        let created = self.renderer.resource_create_3d(resource, create);
        created.map_err(renderer_failed("resource"))?;
        self.charge(resource, charge);
        Ok(Answer::NoData)
    }

    /// Refuses a new resource id once `MAX_LIVE_RESOURCES` are alive, or once the renderer would
    /// hold more than `MAX_LIVE_BYTES` across all of them. A re-created id frees its old charge.
    fn admit(&self, resource: u32, bytes: u64) -> Result<(), u32> {
        // One the guest still has mapped cannot be made again: its memory would go from under it.
        if resource == 0 || self.mapped.contains_key(&resource) {
            return Err(RESP_ERR_INVALID_RESOURCE_ID);
        }
        if self.live.len() >= MAX_LIVE_RESOURCES && !self.live.contains_key(&resource) {
            log::warn!("{}", copy::gpu_too_many(resource, self.live.len()));
            return Err(RESP_ERR_OUT_OF_MEMORY);
        }
        let freed = self.live.get(&resource).copied().unwrap_or(0);
        let held = self.live_bytes.saturating_sub(freed);
        if held.saturating_add(bytes) > MAX_LIVE_BYTES {
            log::warn!("{}", copy::gpu_too_many_bytes(resource, bytes, held));
            return Err(RESP_ERR_OUT_OF_MEMORY);
        }
        Ok(())
    }

    /// Records a created resource and its charge, replacing the charge of a re-created id.
    fn charge(&mut self, resource: u32, bytes: u64) {
        let freed = self.live.insert(resource, bytes);
        self.live_bytes = self.live_bytes - freed.unwrap_or(0) + bytes;
    }

    fn map_blob(&mut self, resource: u32, offset: u64) -> Result<Answer, u32> {
        // A blob already in the window stays where it is; asking the renderer again, and undoing
        // that, would take its memory out from under the guest's mapping.
        if self.mapped.contains_key(&resource) {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let mapping = self
            .renderer
            .map_blob(resource)
            .map_err(renderer_failed("map"))?;
        // The window is mapped in whole host pages; the guest has to keep to them. Nothing is rounded.
        let fits = offset
            .checked_add(mapping.len)
            .is_some_and(|end| end <= self.window);
        let aligned = offset.is_multiple_of(self.page)
            && mapping.len.is_multiple_of(self.page)
            && (mapping.host.as_ptr() as u64).is_multiple_of(self.page);
        if !fits || !aligned {
            log::warn!(
                "{}",
                copy::gpu_blob_misaligned(resource, offset, mapping.len)
            );
            let _ = self.renderer.unmap_blob(resource);
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        // SAFETY: the renderer keeps the mapping until `unmap_blob`, which is only called after
        // the mapper has taken it out of the guest again (UNMAP_BLOB, UNREF).
        let mapped = unsafe { self.mapper.map(offset, mapping.host, mapping.len) };
        if let Err(why) = mapped {
            log::warn!("{}", copy::gpu_renderer_refused("map", &why));
            let _ = self.renderer.unmap_blob(resource);
            return Err(RESP_ERR_UNSPEC);
        }
        self.mapped.insert(resource, (offset, mapping.len));
        Ok(Answer::MapInfo(mapping.map_info))
    }

    fn set_scanout(
        &mut self,
        scanout: u32,
        resource: u32,
        [x, y, width, height]: [u32; 4],
        format: u32,
        size: Option<(u32, u32)>,
    ) -> Result<Answer, u32> {
        if scanout >= SCANOUTS {
            return Err(RESP_ERR_INVALID_SCANOUT_ID);
        }
        // The rectangle sizes the read-back buffer of every flush, so it is held to what a display can be.
        let sane = (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height);
        if resource != 0 && !sane {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        // The read-back at every flush must stay inside the resource, whose size is only known here.
        if let (true, Some((rw, rh))) = (resource != 0, size) {
            let inside = x.checked_add(width).is_some_and(|right| right <= rw)
                && y.checked_add(height).is_some_and(|bottom| bottom <= rh);
            if !inside {
                return Err(RESP_ERR_INVALID_PARAMETER);
            }
        }
        self.scanout = (resource != 0).then_some(Scanout {
            resource,
            x,
            y,
            width,
            height,
            format,
        });
        Ok(Answer::NoData)
    }

    /// Takes back a frame's pixel buffer once it has been presented, to read the next one into.
    pub fn recycle(&mut self, pixels: Vec<u8>) {
        self.spare = pixels;
    }

    /// Adds one frame's read-back time, and logs the rate and average every report period.
    fn count_readback(&mut self, took: std::time::Duration) {
        let (frames, total, since) = &mut self.readback;
        *frames += 1;
        *total += took;
        if since.elapsed() >= READBACK_REPORT_PERIOD {
            log::debug!("{}", copy::gpu_readback(*frames, *total, since.elapsed()));
            self.readback = (0, std::time::Duration::ZERO, std::time::Instant::now());
        }
    }

    /// The shown resource flushed: noted, to be read back by `read_back`.
    fn flush(&mut self, resource: u32) -> Result<Answer, u32> {
        if let Some(shown) = self.scanout.filter(|shown| shown.resource == resource) {
            self.due = Some(shown);
        }
        Ok(Answer::NoData)
    }

    /// Whether a flushed frame waits to be read back.
    pub fn frame_due(&self) -> bool {
        self.due.is_some()
    }

    /// Leaves the flushed frame unread.
    pub fn skip_due(&mut self) {
        self.due = None;
    }

    /// Has what is shown now read back, as if it had just been flushed.
    pub fn show_again(&mut self) {
        self.due = self.scanout;
    }

    /// The flushed frame's pixels, read back from the renderer, to present. `None` when no
    /// frame waits.
    pub fn read_back(&mut self) -> Option<Result<Answer, u32>> {
        let shown = self.due.take()?;
        Some(self.read(shown))
    }

    /// Width and height of the frame that waits to be read back, if one does.
    pub fn due_size(&self) -> Option<(u32, u32)> {
        self.due.map(|shown| (shown.width, shown.height))
    }

    /// As `read_back`, into `into`, which must be exactly the frame's size (see `due_size`), so
    /// the renderer's copy is the only one. Returns the frame's format.
    pub fn read_back_into(&mut self, into: &mut [u8]) -> Option<Result<u32, u32>> {
        let shown = self.due.take()?;
        Some(self.read_into(shown, into).map(|()| shown.format))
    }

    fn read_into(&mut self, shown: Scanout, into: &mut [u8]) -> Result<(), u32> {
        let (stride, len) = frame_size(&shown)?;
        if into.len() != len {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let started = std::time::Instant::now();
        let read = self
            .renderer
            .transfer_read(frame_transfer(&shown, stride), Some(into));
        read.map_err(renderer_failed("read back"))?;
        self.count_readback(started.elapsed());
        Ok(())
    }

    fn read(&mut self, shown: Scanout) -> Result<Answer, u32> {
        let (_, len) = frame_size(&shown)?;
        // Every byte is overwritten by the read; the buffer is only reused, not cleared.
        let mut pixels = std::mem::take(&mut self.spare);
        pixels.resize(len, 0);
        match self.read_into(shown, &mut pixels) {
            Ok(()) => Ok(Answer::Frame {
                width: shown.width,
                height: shown.height,
                format: shown.format,
                pixels,
            }),
            // A failed read still hands the buffer back, so a renderer that keeps failing
            // does not make the next frame allocate a new one.
            Err(error) => {
                self.spare = pixels;
                Err(error)
            }
        }
    }
}

/// A shown frame's row length and total length in bytes.
fn frame_size(shown: &Scanout) -> Result<(u32, usize), u32> {
    let stride = shown.width.checked_mul(BYTES_PER_PIXEL);
    let len = stride.and_then(|stride| (stride as usize).checked_mul(shown.height as usize));
    stride.zip(len).ok_or(RESP_ERR_INVALID_PARAMETER)
}

fn frame_transfer(shown: &Scanout, stride: u32) -> Transfer {
    Transfer {
        resource: shown.resource,
        x: shown.x,
        y: shown.y,
        width: shown.width,
        height: shown.height,
        depth: 1,
        stride,
        ..Transfer::default()
    }
}

impl Drop for Gpu3d {
    fn drop(&mut self) {
        // The guest must not keep pointing at renderer memory that goes away with the renderer.
        for (_, (offset, len)) in self.mapped.drain() {
            let _ = self.mapper.unmap(offset, len);
        }
    }
}

/// Fenced commands whose answers wait for their fence.
#[derive(Default)]
pub struct PendingFences<T> {
    waiting: Vec<(Fence, T)>,
}

impl<T> PendingFences<T> {
    pub fn hold(&mut self, fence: Fence, answer: T) {
        self.waiting.push((fence, answer));
    }

    /// Takes every held answer `done` releases: those on its timeline up to its id, in order.
    pub fn release(&mut self, done: Fence) -> Vec<T> {
        // Extract in place: rebuilding both sides would allocate on every fence.
        self.waiting
            .extract_if(.., |(fence, _)| {
                fence.timeline == done.timeline && fence.id <= done.id
            })
            .map(|(_, answer)| answer)
            .collect()
    }

    /// Takes every held answer on a per-ring timeline of context `ctx`, which is gone.
    pub fn release_context(&mut self, ctx: u32) -> Vec<T> {
        self.waiting
            .extract_if(.., |(fence, _)| {
                fence.timeline.ctx == ctx && fence.timeline.ring.is_some()
            })
            .map(|(_, answer)| answer)
            .collect()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    struct Fake {
        log: Arc<Log>,
        /// Page-aligned memory the fake hands out as its blob: offset into `blob`, and length.
        blob: Vec<u8>,
        at: usize,
        len: usize,
        /// `transfer_read` answers an error instead of pixels, to exercise the failed read.
        reads_fail: bool,
    }

    impl Fake {
        fn note(&self, what: String) -> Result<(), String> {
            self.log.0.lock().unwrap().push(what);
            Ok(())
        }
    }

    impl Renderer for Fake {
        fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
            (index == 0).then_some((3, 0, 4))
        }
        fn capset(&self, id: u32, _version: u32) -> Result<Vec<u8>, String> {
            if id == 3 {
                Ok(vec![1, 2, 3, 4])
            } else {
                Err("no such capset".into())
            }
        }
        fn context_create(&mut self, ctx: u32, init: u32, name: &[u8]) -> Result<(), String> {
            self.note(format!(
                "create {ctx} {init} {}",
                String::from_utf8_lossy(name)
            ))
        }
        fn context_destroy(&mut self, ctx: u32) -> Result<(), String> {
            self.note(format!("destroy {ctx}"))
        }
        fn context_attach(&mut self, ctx: u32, resource: u32) -> Result<(), String> {
            self.note(format!("attach {ctx} {resource}"))
        }
        fn context_detach(&mut self, ctx: u32, resource: u32) -> Result<(), String> {
            self.note(format!("detach {ctx} {resource}"))
        }
        fn resource_create_3d(&mut self, resource: u32, create: Create3d) -> Result<(), String> {
            self.note(format!(
                "res {resource} {}x{} target {}",
                create.width, create.height, create.target
            ))
        }
        fn attach_backing(&mut self, resource: u32, backing: Vec<HostRange>) -> Result<(), String> {
            self.note(format!("backing {resource} {}", backing.len()))
        }
        fn detach_backing(&mut self, resource: u32) -> Result<(), String> {
            self.note(format!("unbacking {resource}"))
        }
        fn resource_unref(&mut self, resource: u32) -> Result<(), String> {
            self.note(format!("unref {resource}"))
        }
        fn transfer_write(&mut self, t: Transfer) -> Result<(), String> {
            self.note(format!("write {} {}x{}", t.resource, t.width, t.height))
        }
        fn transfer_read(&mut self, t: Transfer, into: Option<&mut [u8]>) -> Result<(), String> {
            if self.reads_fail {
                return Err("the fake cannot read back".into());
            }
            if let Some(into) = into {
                into.fill(0x7f);
            }
            self.note(format!("read {} {}x{}", t.resource, t.width, t.height))
        }
        fn submit(&mut self, ctx: u32, commands: &mut [u8], fences: &[u64]) -> Result<(), String> {
            self.note(format!("submit {ctx} {} {fences:?}", commands.len()))
        }
        fn create_blob(
            &mut self,
            blob: Blob,
            backing: Option<Vec<HostRange>>,
        ) -> Result<(), String> {
            self.note(format!(
                "blob {} {} {}",
                blob.resource,
                blob.size,
                backing.is_some()
            ))
        }
        fn map_blob(&mut self, _resource: u32) -> Result<Mapping, String> {
            let host = self.blob[self.at..].as_mut_ptr();
            Ok(Mapping {
                host: NonNull::new(host).unwrap(),
                len: self.len as u64,
                map_info: 1,
            })
        }
        fn unmap_blob(&mut self, resource: u32) -> Result<(), String> {
            self.note(format!("unmapped {resource}"))
        }
        fn create_fence(&mut self, fence: Fence) -> Result<(), String> {
            self.note(format!("fence {}", fence.id))
        }
    }

    #[derive(Default)]
    struct Window(Mutex<Vec<String>>);

    impl BlobMapper for Window {
        unsafe fn map(&self, offset: u64, _host: NonNull<u8>, len: u64) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(format!("map {offset:#x} {len:#x}"));
            Ok(())
        }
        fn unmap(&self, offset: u64, len: u64) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(format!("unmap {offset:#x} {len:#x}"));
            Ok(())
        }
    }

    const PAGE: u64 = 0x4000;

    fn setup(blob_len: usize) -> (Gpu3d, Arc<Log>, Arc<Window>) {
        setup_with(blob_len, false)
    }

    /// A display of 64x32 that shows resource 5, on a renderer whose pictures are all `0x7f`.
    pub fn showing() -> Gpu3d {
        let (mut gpu, _, _) = setup(PAGE as usize);
        run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, 64, 32])).unwrap();
        run(&mut gpu, CMD_SET_SCANOUT, 0, &words(&[0, 0, 64, 32, 0, 5])).unwrap();
        gpu
    }

    pub fn flush(gpu: &mut Gpu3d) {
        run(gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])).unwrap();
    }

    pub fn unref(gpu: &mut Gpu3d) {
        run(gpu, CMD_UNREF, 0, &words(&[5, 0])).unwrap();
    }

    /// As `setup`; with `reads_fail` the renderer's every read-back fails.
    fn setup_with(blob_len: usize, reads_fail: bool) -> (Gpu3d, Arc<Log>, Arc<Window>) {
        let log = Arc::new(Log::default());
        // An over-allocation lets the fake hand out a page-aligned pointer.
        let blob = vec![0u8; blob_len + PAGE as usize];
        let at = blob.as_ptr().align_offset(PAGE as usize);
        let fake = Fake {
            log: Arc::clone(&log),
            blob,
            at,
            len: blob_len,
            reads_fail,
        };
        let window = Arc::new(Window::default());
        let gpu = Gpu3d::new(
            Box::new(fake),
            Arc::clone(&window) as Arc<dyn BlobMapper>,
            1 << 30,
            PAGE,
        );
        (gpu, log, window)
    }

    fn memory() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap()
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn header(kind: u32, ctx: u32) -> Header {
        Header {
            kind,
            ctx,
            ..Header::default()
        }
    }

    fn run(gpu: &mut Gpu3d, kind: u32, ctx: u32, body: &[u8]) -> Result<Answer, u32> {
        gpu.execute(&memory(), &header(kind, ctx), &mut &body[..])
    }

    #[test]
    fn capsets_contexts_and_submissions_reach_the_renderer() {
        let (mut gpu, log, _) = setup(PAGE as usize);
        assert_eq!(
            run(&mut gpu, CMD_GET_CAPSET_INFO, 0, &words(&[0, 0])),
            Ok(Answer::CapsetInfo {
                id: 3,
                version: 0,
                size: 4
            })
        );
        assert_eq!(
            run(&mut gpu, CMD_GET_CAPSET_INFO, 0, &words(&[1, 0])),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        assert_eq!(
            run(&mut gpu, CMD_GET_CAPSET, 0, &words(&[3, 0])),
            Ok(Answer::Capset(vec![1, 2, 3, 4]))
        );
        assert_eq!(
            run(&mut gpu, CMD_GET_CAPSET, 0, &words(&[9, 0])),
            Err(RESP_ERR_UNSPEC)
        );

        let mut create = words(&[4, 3]);
        create.extend(b"game");
        create.resize(8 + DEBUG_NAME_LEN, 0);
        assert_eq!(
            run(&mut gpu, CMD_CTX_CREATE, 7, &create),
            Ok(Answer::NoData)
        );
        let mut submit = words(&[5, 1]);
        submit.extend([9; 5]);
        submit.extend(42u64.to_le_bytes());
        assert_eq!(run(&mut gpu, CMD_SUBMIT_3D, 7, &submit), Ok(Answer::NoData));
        let allocation = gpu.fences.as_ptr();
        let mut submit = words(&[5, 1]);
        submit.extend([9; 5]);
        submit.extend(43u64.to_le_bytes());
        assert_eq!(run(&mut gpu, CMD_SUBMIT_3D, 7, &submit), Ok(Answer::NoData));
        assert_eq!(gpu.fences.as_ptr(), allocation);
        // A submission longer than its body is refused before the renderer sees it.
        assert_eq!(
            run(&mut gpu, CMD_SUBMIT_3D, 7, &words(&[64, 0])),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        assert_eq!(
            *log.0.lock().unwrap(),
            ["create 7 3 game", "submit 7 5 [42]", "submit 7 5 [43]"]
        );
    }

    #[test]
    fn backing_entries_reuse_their_storage() {
        let (mut gpu, log, _) = setup(PAGE as usize);
        let mut backing = words(&[1, 2]);
        for (addr, len) in [(0u64, 4u32), (4, 4)] {
            backing.extend(addr.to_le_bytes());
            backing.extend(len.to_le_bytes());
            backing.extend(0u32.to_le_bytes());
        }
        assert_eq!(
            run(&mut gpu, CMD_ATTACH_BACKING, 0, &backing),
            Ok(Answer::NoData)
        );
        let allocation = gpu.entries.as_ptr();
        assert_eq!(
            run(&mut gpu, CMD_ATTACH_BACKING, 0, &backing),
            Ok(Answer::NoData)
        );
        assert_eq!(gpu.entries.as_ptr(), allocation);
        assert_eq!(gpu.entries, [(0, 4), (4, 4)]);
        assert_eq!(*log.0.lock().unwrap(), ["backing 1 2", "backing 1 2"]);
    }

    #[test]
    fn resources_too_big_for_any_real_use_are_refused() {
        let (mut gpu, log, _) = setup(PAGE as usize);
        let create = |resource, target, width, height, depth, layers| {
            words(&[
                resource, target, 1, 0, width, height, depth, layers, 0, 0, 0,
            ])
        };
        let huge = create(1, PIPE_TEXTURE_2D, 8192, 8192, 8192, 1);
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &huge),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        let buffer = create(2, PIPE_BUFFER, u32::MAX, 1, 1, 1);
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &buffer),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        // A buffer's other sizes may not be multiplied out past 64 bits.
        let wide = create(5, PIPE_BUFFER, u32::MAX, 8192, 8192, 8192);
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &wide),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        let mut blob = words(&[3, 2, 1, 0]);
        blob.extend(0u64.to_le_bytes());
        blob.extend((MAX_BLOB_BYTES + 1).to_le_bytes());
        assert_eq!(
            run(&mut gpu, CMD_CREATE_BLOB, 7, &blob),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        assert!(log.0.lock().unwrap().is_empty());
        let fits = create(4, PIPE_TEXTURE_2D, 1024, 1024, 1, 1);
        assert_eq!(run(&mut gpu, CMD_CREATE_3D, 0, &fits), Ok(Answer::NoData));
    }

    #[test]
    fn contexts_past_the_cap_are_refused_until_one_is_destroyed() {
        let (mut gpu, _, _) = setup(PAGE as usize);
        let mut create = words(&[0, 0]);
        create.extend([0u8; DEBUG_NAME_LEN]);
        for ctx in 1..=MAX_CONTEXTS as u32 {
            assert_eq!(
                run(&mut gpu, CMD_CTX_CREATE, ctx, &create),
                Ok(Answer::NoData)
            );
        }
        let one_more = MAX_CONTEXTS as u32 + 1;
        assert_eq!(
            run(&mut gpu, CMD_CTX_CREATE, one_more, &create),
            Err(RESP_ERR_OUT_OF_MEMORY)
        );
        // An id already alive is not a new context, and a destroyed one makes room.
        assert_eq!(
            run(&mut gpu, CMD_CTX_CREATE, 1, &create),
            Ok(Answer::NoData)
        );
        assert_eq!(run(&mut gpu, CMD_CTX_DESTROY, 1, &[]), Ok(Answer::NoData));
        assert_eq!(
            run(&mut gpu, CMD_CTX_CREATE, one_more, &create),
            Ok(Answer::NoData)
        );
    }

    #[test]
    fn resources_past_the_renderer_total_are_refused_until_one_is_let_go() {
        let (mut gpu, _, _) = setup(PAGE as usize);
        let buffer =
            |resource, bytes| words(&[resource, PIPE_BUFFER, 1, 0, bytes, 1, 1, 1, 0, 0, 0]);
        let giga = 1u32 << 30; // `MAX_BUFFER_BYTES`: one fits the total eight times.
        for resource in 1..=8u32 {
            assert_eq!(
                run(&mut gpu, CMD_CREATE_3D, 0, &buffer(resource, giga)),
                Ok(Answer::NoData),
                "resource {resource}"
            );
        }
        // The renderer now holds the whole total: a ninth large one is refused...
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &buffer(9, giga)),
            Err(RESP_ERR_OUT_OF_MEMORY)
        );
        // ...but re-making one that is alive frees its own charge first.
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &buffer(1, giga)),
            Ok(Answer::NoData)
        );
        // Letting one go makes room again, and only for one.
        assert_eq!(
            run(&mut gpu, CMD_UNREF, 0, &words(&[1, 0])),
            Ok(Answer::NoData)
        );
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &buffer(9, giga)),
            Ok(Answer::NoData)
        );
        assert_eq!(
            run(&mut gpu, CMD_CREATE_3D, 0, &buffer(10, giga)),
            Err(RESP_ERR_OUT_OF_MEMORY)
        );
        // The total is a total: even a small one is refused while it is full.
        assert_eq!(
            run(
                &mut gpu,
                CMD_CREATE_3D,
                0,
                &words(&[11, PIPE_BUFFER, 1, 0, 4096, 1, 1, 1, 0, 0, 0])
            ),
            Err(RESP_ERR_OUT_OF_MEMORY)
        );
    }

    #[test]
    fn a_mapped_blob_joins_the_window_and_leaves_it_on_unmap_or_unref() {
        let (mut gpu, log, window) = setup(2 * PAGE as usize);
        let mut blob = words(&[11, 2, 1, 0]);
        blob.extend(0u64.to_le_bytes());
        blob.extend((2 * PAGE).to_le_bytes());
        assert_eq!(run(&mut gpu, CMD_CREATE_BLOB, 7, &blob), Ok(Answer::NoData));
        let mut map = words(&[11, 0]);
        map.extend((4 * PAGE).to_le_bytes());
        assert_eq!(run(&mut gpu, CMD_MAP_BLOB, 7, &map), Ok(Answer::MapInfo(1)));
        // Mapping it a second time, or somewhere not page-aligned, is refused.
        assert_eq!(
            run(&mut gpu, CMD_MAP_BLOB, 7, &map),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        // So is making it again while it is mapped.
        assert_eq!(
            run(&mut gpu, CMD_CREATE_BLOB, 7, &blob),
            Err(RESP_ERR_INVALID_RESOURCE_ID)
        );
        // ...and leaves the renderer's mapping, which the guest still uses, alone.
        assert!(!log.0.lock().unwrap().contains(&"unmapped 11".to_owned()));
        assert_eq!(
            run(&mut gpu, CMD_UNMAP_BLOB, 7, &words(&[11, 0])),
            Ok(Answer::NoData)
        );
        let mut crooked = words(&[11, 0]);
        crooked.extend((PAGE + 1).to_le_bytes());
        assert_eq!(
            run(&mut gpu, CMD_MAP_BLOB, 7, &crooked),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        assert_eq!(run(&mut gpu, CMD_MAP_BLOB, 7, &map), Ok(Answer::MapInfo(1)));
        assert_eq!(
            run(&mut gpu, CMD_UNREF, 0, &words(&[11, 0])),
            Ok(Answer::NoData)
        );
        assert_eq!(
            *window.0.lock().unwrap(),
            [
                "map 0x10000 0x8000",
                "unmap 0x10000 0x8000",
                "map 0x10000 0x8000",
                "unmap 0x10000 0x8000"
            ]
        );
        assert!(log.0.lock().unwrap().contains(&"unref 11".to_owned()));
    }

    #[test]
    fn scanout_outside_its_resource_and_oversized_textures_are_refused() {
        let (mut gpu, _, _) = setup(PAGE as usize);
        let too_big = MAX_DIMENSION + 1;
        assert_eq!(
            run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, too_big, 32])),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        assert_eq!(
            run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, 64, 32])),
            Ok(Answer::NoData)
        );
        for rect in [
            [0, 0, 65, 32],
            [1, 0, 64, 32],
            [0, 0, 64, 33],
            [u32::MAX, 0, 2, 1],
        ] {
            let mut body = words(&rect);
            body.extend(words(&[0, 5]));
            assert_eq!(
                run(&mut gpu, CMD_SET_SCANOUT, 0, &body),
                Err(RESP_ERR_INVALID_PARAMETER),
                "{rect:?}"
            );
        }
    }

    #[test]
    fn a_flushed_scanout_is_read_straight_into_the_memory_given() {
        let (mut gpu, _, _) = setup(PAGE as usize);
        run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, 64, 32])).unwrap();
        run(&mut gpu, CMD_SET_SCANOUT, 0, &words(&[0, 0, 64, 32, 0, 5])).unwrap();
        assert_eq!(gpu.due_size(), None);
        run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])).unwrap();
        assert_eq!(gpu.due_size(), Some((64, 32)));
        // A slot of the wrong size is refused, and the frame is not kept due for it.
        assert_eq!(
            gpu.read_back_into(&mut [0; 16]),
            Some(Err(RESP_ERR_INVALID_PARAMETER))
        );
        assert!(!gpu.frame_due());
        run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])).unwrap();
        let mut slot = vec![0; 64 * 32 * BYTES_PER_PIXEL as usize];
        assert_eq!(gpu.read_back_into(&mut slot), Some(Ok(2)));
        assert!(slot.iter().all(|byte| *byte == 0x7f));
        assert_eq!(gpu.read_back_into(&mut slot), None);
    }

    #[test]
    fn a_failed_read_back_keeps_the_buffer_for_the_next_frame() {
        // The spare buffer is taken for every read and only handed back through `recycle` on
        // success; a renderer that keeps failing must not cost a fresh allocation per frame.
        let (mut gpu, _, _) = setup_with(PAGE as usize, true);
        run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, 64, 32])).unwrap();
        run(&mut gpu, CMD_SET_SCANOUT, 0, &words(&[0, 0, 64, 32, 0, 5])).unwrap();
        assert!(gpu.spare.is_empty());
        run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])).unwrap();
        assert!(gpu.read_back().unwrap().is_err());
        // The failed read's buffer is back in the spare, sized for the next one.
        assert_eq!(gpu.spare.len(), 64 * 32 * BYTES_PER_PIXEL as usize);
        // A second failed read reuses it: still one buffer, still the same size.
        run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])).unwrap();
        assert!(gpu.read_back().unwrap().is_err());
        assert_eq!(gpu.spare.len(), 64 * 32 * BYTES_PER_PIXEL as usize);
    }

    #[test]
    fn a_flushed_scanout_is_read_back_from_the_renderer() {
        let (mut gpu, _, _) = setup(PAGE as usize);
        assert_eq!(
            run(&mut gpu, CMD_CREATE_2D, 0, &words(&[5, 2, 64, 32])),
            Ok(Answer::NoData)
        );
        assert_eq!(
            run(&mut gpu, CMD_SET_SCANOUT, 0, &words(&[0, 0, 64, 32, 0, 5])),
            Ok(Answer::NoData)
        );
        assert_eq!(
            run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 64, 32, 5, 0])),
            Ok(Answer::NoData)
        );
        let flushed = gpu.read_back().unwrap().unwrap();
        let Answer::Frame {
            width,
            height,
            format,
            pixels,
        } = flushed
        else {
            panic!("no frame");
        };
        assert_eq!(
            (width, height, format, pixels.len()),
            (64, 32, 2, 64 * 32 * 4)
        );
        assert!(pixels.iter().all(|byte| *byte == 0x7f));
        // A resource that is not shown flushes to nothing.
        assert_eq!(
            run(&mut gpu, CMD_FLUSH, 0, &words(&[0, 0, 1, 1, 6, 0])),
            Ok(Answer::NoData)
        );
        assert!(gpu.read_back().is_none());
        assert_eq!(
            run(&mut gpu, CMD_SET_SCANOUT, 0, &words(&[0, 0, 1, 1, 1, 5])),
            Err(RESP_ERR_INVALID_SCANOUT_ID)
        );
        // A rectangle no display has is refused, so a flush never sizes a buffer from it.
        let huge = words(&[0, 0, u32::MAX, u32::MAX, 0, 5]);
        assert_eq!(
            run(&mut gpu, CMD_SET_SCANOUT, 0, &huge),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        let empty = words(&[0, 0, 0, 32, 0, 5]);
        assert_eq!(
            run(&mut gpu, CMD_SET_SCANOUT, 0, &empty),
            Err(RESP_ERR_INVALID_PARAMETER)
        );
        // Resource zero still turns the scanout off, whatever the rectangle.
        let off = words(&[0, 0, 0, 0, 0, 0]);
        assert_eq!(run(&mut gpu, CMD_SET_SCANOUT, 0, &off), Ok(Answer::NoData));
    }

    #[test]
    fn fenced_answers_wait_for_their_fence_on_their_own_timeline() {
        let ring = |ctx, ring| Timeline {
            ctx,
            ring: Some(ring),
        };
        let fence = |id, timeline| Fence { id, timeline };
        let mut pending = PendingFences::default();
        pending.hold(fence(1, ring(7, 0)), "a");
        pending.hold(fence(2, ring(7, 0)), "b");
        pending.hold(fence(1, ring(7, 1)), "c");
        pending.hold(fence(5, Timeline { ctx: 0, ring: None }), "d");
        let capacity = pending.waiting.capacity();
        assert_eq!(pending.release(fence(1, ring(7, 0))), ["a"]);
        assert!(pending.release(fence(9, ring(8, 0))).is_empty());
        assert_eq!(pending.release(fence(3, ring(7, 0))), ["b"]);
        assert_eq!(
            pending.release(fence(5, Timeline { ctx: 0, ring: None })),
            ["d"]
        );
        assert_eq!(pending.release(fence(1, ring(7, 1))), ["c"]);
        assert!(pending.waiting.is_empty());
        assert!(
            pending.waiting.capacity() >= capacity,
            "releasing answers must retain waiting storage"
        );

        // A destroyed context's answers all go; the global timeline's and others' stay.
        pending.hold(fence(8, ring(7, 0)), "e");
        pending.hold(fence(9, ring(7, 3)), "f");
        pending.hold(fence(8, ring(6, 0)), "g");
        pending.hold(fence(8, Timeline { ctx: 0, ring: None }), "h");
        let capacity = pending.waiting.capacity();
        assert_eq!(pending.release_context(7), ["e", "f"]);
        assert_eq!(pending.waiting.len(), 2);
        assert!(
            pending.waiting.capacity() >= capacity,
            "context release must retain waiting storage"
        );
        pending.waiting.clear();

        let fenced = Header {
            flags: VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX,
            fence: 4,
            ctx: 7,
            ring: 2,
            ..Header::default()
        };
        assert_eq!(Fence::of(&fenced), Some(fence(4, ring(7, 2))));
        let global = Header {
            flags: VIRTIO_GPU_FLAG_FENCE,
            ..fenced
        };
        assert_eq!(
            Fence::of(&global).unwrap().timeline,
            Timeline { ctx: 0, ring: None }
        );
        assert_eq!(Fence::of(&Header::default()), None);
    }
}
