//! Thin Vello GPU (formerly Vello Hybrid)/wgpu adapter for TRust's Hybrid
//! renderer.
//!
//! Browser, layout, and display-list code never see Vello or wgpu types.  The
//! adapter retains the device, pipelines, glyph/image atlases, depth buffer and
//! surface across frames; only Vello GPU's documented per-frame `Scene` packet
//! is rebuilt.  The CPU backend remains the reference and clean fallback.
//!
//! Vello GPU 0.3 limitations relevant to this adapter are intentionally
//! quarantined here: mask layers and complex filter graphs can panic, some
//! non-isolated destructive blends are unsupported, glyph-atlas caching is
//! still experimental, and several allocation failures panic instead of
//! returning `RenderError`. TRust uses isolated single-primitive color filters;
//! complex graphs and Vello mask layers are not emitted. CSS masks instead
//! composite as isolated destination-in/source-in/source-out layers, which
//! Hybrid schedules over their parent group. The desktop contains a
//! backend panic/error by dropping Hybrid and replaying the unchanged list on
//! CPU. Making those failure paths fallible and stabilizing resource lifetime
//! APIs are good upstream Vello contributions.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vello_common::kurbo::{Affine, BezPath, Rect};
use vello_common::paint::ImageSource;
use vello_common::peniko::{ImageBrush, ImageQuality, ImageSampler};
use vello_gpu::{
    ClearSettings, RenderSize, RenderTargetConfig, Resources, TargetInit, TextureBindings,
};
use wgpu::{CurrentSurfaceTexture, SurfaceConfiguration, TextureFormat, TextureView};
use winit::event_loop::OwnedDisplayHandle;
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::Window;

use super::vello_cpu::{
    BackdropPaint, EffectImage, EncodeBase, ImageCacheKey, MAX_REGISTERED_IMAGES, OpenLayer,
    OwnedRgbaFrame, RasterClips, VelloCpuRenderer, conic_transform, decoration_strokes,
    destination_in, erase_blend, gradient_extend, inset_shadow_hole, inset_shadow_ring,
    native_clip_path, native_filter, offset_shape, outside_shape_path, point_bounds,
    premultiplied_pixmap, premultiply_rgba, radial_aspect_transform, radial_gradient,
    rect_is_visible, rect_path, shadow_blur, shape_fill, shape_is_visible, shape_path,
    simple_rounded_rect, text_shadow_blur, vello_affine, vello_blend, vello_color,
    vello_css_filter, vello_rect, vello_stops, vello_stroke,
};
use super::video_gpu::VideoConverter;
use super::{
    Affine2d, CssRect, DisplayCommand, ImageFit, ImageHandle, ImageResource, ImageSampling,
    PaintBrush, PaintColor, Primitive, RasterBackend, RasterFrame, RendererKind, Scene,
    is_desktop_heart_image_handle, raster_damage,
};
use crate::core::{CssPoint, PhysicalSize};

const GPU_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const ATLAS_RETIREMENT_FIRST_POLL: Duration = Duration::from_millis(16);
const ATLAS_RETIREMENT_MAX_INTERVAL: Duration = Duration::from_millis(256);
// Vello GPU 0.3's default image atlases are 4096x4096. Keep uploads within
// that allocation boundary even on devices advertising larger 2D textures.
const HYBRID_IMAGE_ATLAS_LIMIT: u32 = 4096;

struct CachedImage {
    source: ImageSource,
    upload_width: u32,
    upload_height: u32,
    // CSS Images 3 §4: natural dimensions drive concrete object sizing. The
    // backend upload may be downsampled, but these values must remain natural.
    width: u32,
    height: u32,
    revision: u64,
    last_used_frame: u64,
}

struct HeadlessTarget {
    texture: wgpu::Texture,
    view: TextureView,
    readback: wgpu::Buffer,
    bytes_per_row: u32,
    size: PhysicalSize,
}

struct WindowTarget {
    texture: wgpu::Texture,
    view: TextureView,
    size: PhysicalSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented,
    Skipped,
}

/// One retirement ticket covers all submitted atlas changes on a device.
#[derive(Default)]
struct AtlasRetirements {
    pending: Mutex<Option<AtlasRetirement>>,
}

struct AtlasRetirement {
    submission: wgpu::SubmissionIndex,
    next_poll: Instant,
    expires: Instant,
    interval: Duration,
}

impl AtlasRetirements {
    fn schedule(&self, submission: wgpu::SubmissionIndex, now: Instant) {
        let mut pending = self.pending.lock().unwrap();
        let first_poll = now + ATLAS_RETIREMENT_FIRST_POLL;
        // The desktop submits through one event loop. The latest submission
        // also covers work from older atlas changes on the shared queue.
        *pending = Some(AtlasRetirement {
            submission,
            next_poll: pending
                .as_ref()
                .map_or(first_poll, |ticket| ticket.next_poll.min(first_poll)),
            expires: now + GPU_WAIT_TIMEOUT,
            interval: ATLAS_RETIREMENT_FIRST_POLL,
        });
    }

    fn poll(
        &self,
        device: &wgpu::Device,
        lost: &Mutex<Option<String>>,
        now: Instant,
    ) -> Option<Instant> {
        let mut pending = self.pending.lock().unwrap();
        let ticket = pending.as_mut()?;
        if lost.lock().unwrap().is_some() {
            *pending = None;
            return None;
        }
        if now < ticket.next_poll {
            return Some(ticket.next_poll);
        }
        // A submit only retires work already complete at that moment. Check
        // this fence without waiting for the GPU or for another repaint.
        // wgpu-core can panic after reporting a device loss to its callback.
        let result = catch_unwind(AssertUnwindSafe(|| {
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(ticket.submission.clone()),
                timeout: Some(Duration::ZERO),
            })
        }));
        if matches!(result, Ok(Err(wgpu::PollError::Timeout))) && now < ticket.expires {
            ticket.interval = (ticket.interval * 2).min(ATLAS_RETIREMENT_MAX_INTERVAL);
            ticket.next_poll = (now + ticket.interval).min(ticket.expires);
            Some(ticket.next_poll)
        } else {
            *pending = None;
            None
        }
    }
}

/// The GPU device Hybrid renderers share: a browser's windows draw with one
/// device, queue and driver context, as one GPU process serves every window
/// of Chromium and Firefox. Each renderer keeps its own surface, pipelines
/// and atlases. A lost device serves no new renderer.
#[derive(Clone)]
pub struct HybridDevice {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// The latest validation error, for the renderer that checks next.
    failure: Arc<Mutex<Option<String>>>,
    /// Why the device was lost: every renderer on it fails over.
    lost: Arc<Mutex<Option<String>>>,
    atlas_retirements: Arc<AtlasRetirements>,
}

impl HybridDevice {
    fn new(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Self {
        let failure = Arc::new(Mutex::new(None));
        let validation_failure = Arc::clone(&failure);
        device.on_uncaptured_error(Arc::new(move |error| {
            *validation_failure.lock().unwrap() = Some(error.to_string());
        }));
        let lost = Arc::new(Mutex::new(None));
        let device_lost = Arc::clone(&lost);
        device.set_device_lost_callback(move |reason, message| {
            *device_lost.lock().unwrap() = Some(format!("GPU device lost ({reason:?}): {message}"));
        });
        Self {
            instance,
            adapter,
            device,
            queue,
            failure,
            lost,
            atlas_retirements: Arc::default(),
        }
    }

    pub fn is_lost(&self) -> bool {
        self.lost.lock().unwrap().is_some()
    }

    /// Service outstanding atlas retirement even after its window changes
    /// renderers or closes while this shared device remains cached.
    pub fn poll_atlas_retirement(&self, now: Instant) -> Option<Instant> {
        self.atlas_retirements.poll(&self.device, &self.lost, now)
    }
}

/// Retained accelerated renderer. It can either own a presentable winit
/// surface or a reusable off-screen texture for differential tests.
pub struct VelloHybridRenderer {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: vello_gpu::Renderer,
    resources: Resources,
    texture_bindings: TextureBindings,
    /// Depth24Plus attachment for early-z rejection of overdrawn opaque strips,
    /// recreated when the render size changes.
    depth: Option<((u16, u16), TextureView)>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: Option<SurfaceConfiguration>,
    window: Option<Arc<Window>>,
    format: TextureFormat,
    size: PhysicalSize,
    images: HashMap<ImageCacheKey, CachedImage>,
    frame_images: super::frame_images::FrameImages,
    frame_id: u64,
    /// Image revisions and atlas moves become valid together when the frame
    /// encoder is submitted successfully. An error or panic can interrupt it.
    frame_incomplete: bool,
    headless: Option<HeadlessTarget>,
    window_target: Option<WindowTarget>,
    damage_target: Option<WindowTarget>,
    retained_window_valid: bool,
    surface_copy_dst: bool,
    rgba: Vec<u8>,
    presented: Vec<u32>,
    device_failure: Arc<Mutex<Option<String>>>,
    device_lost: Arc<Mutex<Option<String>>>,
    atlas_retirements: Arc<AtlasRetirements>,
    adapter_name: String,
    /// The CPU reference renderer that rasterizes effects the GPU path does
    /// not run (SVG filter graphs, Backdrop Root Images), created only while
    /// scenes use them, so both backends filter identical pixels.
    effects: Option<Box<VelloCpuRenderer>>,
    /// Converts video frames into the image atlas, created with the first.
    video: Option<VideoConverter>,
}

impl VelloHybridRenderer {
    /// Initialize a GPU renderer compatible with `window`. The future only
    /// covers adapter/device negotiation; rendering remains synchronous with
    /// the winit redraw callback and does not create a polling loop.
    pub async fn new_window(window: Arc<Window>) -> Result<Self, String> {
        request_hybrid_renderer(Some(&window), None).await
    }

    /// Initialize with the compositor connection for the Wayland EGL fallback.
    /// The event-loop handle is independent of the window's surface lifetime.
    pub async fn new_window_with_display(
        window: Arc<Window>,
        display: OwnedDisplayHandle,
    ) -> Result<Self, String> {
        let wayland_display = display
            .display_handle()
            .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)))
            .then_some(&display);
        request_hybrid_renderer(Some(&window), wayland_display).await
    }

    /// A renderer for `window` on the device `gpu` that another window's
    /// renderer already uses (`device`), when that device can present to it.
    pub fn new_window_on(gpu: &HybridDevice, window: Arc<Window>) -> Result<Self, String> {
        if gpu.is_lost() {
            return Err(String::from("the shared GPU device was lost"));
        }
        let surface = gpu
            .instance
            .create_surface(Arc::clone(&window))
            .map_err(|error| format!("could not create Hybrid surface: {error}"))?;
        if !gpu.adapter.is_surface_supported(&surface) {
            return Err(String::from(
                "the shared GPU device cannot present to this window",
            ));
        }
        Self::for_surface(gpu.clone(), surface, window)
    }

    /// The device this renderer draws with, for other windows to share.
    pub fn device(&self) -> HybridDevice {
        HybridDevice {
            instance: self.instance.clone(),
            adapter: self.adapter.clone(),
            device: self.device.clone(),
            queue: self.queue.clone(),
            failure: Arc::clone(&self.device_failure),
            lost: Arc::clone(&self.device_lost),
            atlas_retirements: Arc::clone(&self.atlas_retirements),
        }
    }

    /// Service outstanding atlas retirement and return its next wake deadline.
    pub fn poll_atlas_retirement(&self, now: Instant) -> Option<Instant> {
        self.atlas_retirements
            .poll(&self.device, &self.device_lost, now)
    }

    fn for_surface(
        gpu: HybridDevice,
        surface: wgpu::Surface<'static>,
        window: Arc<Window>,
    ) -> Result<Self, String> {
        let size = physical_size(window.inner_size().width, window.inner_size().height);
        ensure_device_size(&gpu.device, size)?;
        let capabilities = surface.get_capabilities(&gpu.adapter);
        let format = preferred_surface_format(&capabilities.formats)
            .ok_or_else(|| String::from("Hybrid surface reports no texture formats"))?;
        let mut config = surface
            .get_default_config(&gpu.adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| String::from("Hybrid adapter cannot configure this surface"))?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoVsync;
        config.desired_maximum_frame_latency = 2;
        let surface_copy_dst = capabilities.usages.contains(wgpu::TextureUsages::COPY_DST);
        if surface_copy_dst {
            config.usage |= wgpu::TextureUsages::COPY_DST;
        }
        if !size.is_empty() {
            surface.configure(&gpu.device, &config);
        }
        Self::from_device(
            gpu,
            format,
            size,
            Some(surface),
            Some(config),
            Some(window),
            surface_copy_dst,
        )
    }

    /// Initialize a window-free renderer. Used only by parity/regression tools;
    /// production Hybrid presentation never performs a GPU-to-CPU readback.
    pub async fn new_headless() -> Result<Self, String> {
        request_hybrid_renderer(None, None).await
    }

    fn from_device(
        gpu: HybridDevice,
        format: TextureFormat,
        size: PhysicalSize,
        surface: Option<wgpu::Surface<'static>>,
        surface_config: Option<SurfaceConfiguration>,
        window: Option<Arc<Window>>,
        surface_copy_dst: bool,
    ) -> Result<Self, String> {
        let HybridDevice {
            instance,
            adapter,
            device,
            queue,
            failure,
            lost,
            atlas_retirements,
        } = gpu;
        ensure_device_size(&device, size)?;
        let (renderer, resources) = Self::create_painter(&device, format, size)?;
        let adapter_name = adapter.get_info().name;
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            renderer,
            resources,
            texture_bindings: TextureBindings::new(),
            depth: None,
            surface,
            surface_config,
            window,
            format,
            size,
            images: HashMap::new(),
            frame_images: super::frame_images::FrameImages::default(),
            frame_id: 0,
            frame_incomplete: false,
            headless: None,
            window_target: None,
            damage_target: None,
            retained_window_valid: false,
            surface_copy_dst,
            rgba: Vec::new(),
            presented: Vec::new(),
            device_failure: failure,
            device_lost: lost,
            atlas_retirements,
            adapter_name,
            effects: None,
            video: None,
        })
    }

    fn create_painter(
        device: &wgpu::Device,
        format: TextureFormat,
        size: PhysicalSize,
    ) -> Result<(vello_gpu::Renderer, Resources), String> {
        Ok(vello_gpu::Renderer::new_with_adaptive_image_atlases(
            device,
            &RenderTargetConfig {
                format,
                width: vello_extent(size.width)?,
                height: vello_extent(size.height)?,
            },
            vello_gpu::RenderSettings::default(),
        ))
    }

    fn begin_frame(
        &mut self,
        size: PhysicalSize,
        label: &str,
    ) -> Result<wgpu::CommandEncoder, String> {
        if self.frame_incomplete {
            // Cached IDs can name texels whose upload or relocation was
            // discarded. Replay from the scene's sources on the next draw.
            (self.renderer, self.resources) =
                Self::create_painter(&self.device, self.format, size)?;
            self.images.clear();
            self.video = None;
            self.headless = None;
            self.retained_window_valid = false;
        }
        self.frame_incomplete = true;
        Ok(self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) }))
    }

    pub fn kind(&self) -> RendererKind {
        RendererKind::Hybrid
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    pub fn resize(&mut self, size: PhysicalSize) -> Result<(), String> {
        if self.size != size {
            self.window_target = None;
            self.damage_target = None;
            self.retained_window_valid = false;
        }
        self.size = size;
        self.headless = None;
        if size.is_empty() {
            return Ok(());
        }
        ensure_device_size(&self.device, size)?;
        if let (Some(surface), Some(config)) = (&self.surface, &mut self.surface_config)
            && (config.width != size.width || config.height != size.height)
        {
            config.width = size.width;
            config.height = size.height;
            surface.configure(&self.device, config);
        }
        Ok(())
    }

    /// Drop only the platform surface while preserving device, pipelines and
    /// caches. This follows winit's suspend contract on platforms where a
    /// native surface cannot remain alive while suspended.
    pub fn suspend(&mut self) {
        self.surface = None;
        self.retained_window_valid = false;
    }

    pub fn resume(&mut self, window: Arc<Window>) -> Result<(), String> {
        self.window = Some(Arc::clone(&window));
        let surface = self
            .instance
            .create_surface(window)
            .map_err(|error| format!("could not recreate Hybrid surface: {error}"))?;
        let capabilities = surface.get_capabilities(&self.adapter);
        if !capabilities.formats.contains(&self.format) {
            return Err(format!(
                "resumed surface no longer supports Hybrid format {:?}",
                self.format
            ));
        }
        self.surface_copy_dst = capabilities.usages.contains(wgpu::TextureUsages::COPY_DST);
        if let Some(config) = &mut self.surface_config {
            config.usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
            if self.surface_copy_dst {
                config.usage |= wgpu::TextureUsages::COPY_DST;
            }
            if !self.size.is_empty() {
                surface.configure(&self.device, config);
            }
        }
        self.retained_window_valid = false;
        self.surface = Some(surface);
        Ok(())
    }

    /// Render directly into the swapchain. Surface timeout/occlusion is a
    /// skipped frame, not a renderer failure and not a redraw spin.
    pub fn present(&mut self, scene: &Scene) -> Result<PresentOutcome, String> {
        self.present_damage(scene, None)
    }

    /// Present a complete scene while rasterizing only `damage` when a valid
    /// retained window texture exists. The full target is still copied to the
    /// swapchain because desktop compositors own exposure; only Vello's paint,
    /// glyph, image, and filter work is narrowed. Unsupported surface-copy
    /// capabilities and invalid retained contents automatically repaint fully.
    pub fn present_damage(
        &mut self,
        scene: &Scene,
        damage: Option<CssRect>,
    ) -> Result<PresentOutcome, String> {
        match catch_unwind(AssertUnwindSafe(|| self.present_inner(scene, damage))) {
            Ok(result) => result,
            Err(payload) => Err(format!(
                "Vello Hybrid panicked while rendering: {}",
                panic_message(payload)
            )),
        }
    }

    fn present_inner(
        &mut self,
        scene: &Scene,
        damage: Option<CssRect>,
    ) -> Result<PresentOutcome, String> {
        self.check_device()?;
        self.resize(scene.viewport.physical)?;
        if self.size.is_empty() {
            return Ok(PresentOutcome::Skipped);
        }
        for attempt in 0..2 {
            let current = self.acquire_surface()?;
            let (texture, reconfigure_after) = match current {
                CurrentSurfaceTexture::Success(texture) => (texture, false),
                CurrentSurfaceTexture::Suboptimal(texture) => (texture, true),
                CurrentSurfaceTexture::Timeout | CurrentSurfaceTexture::Occluded => {
                    return Ok(PresentOutcome::Skipped);
                }
                CurrentSurfaceTexture::Outdated => {
                    self.configure_surface()?;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(String::from(
                        "Hybrid surface remained outdated after configure",
                    ));
                }
                CurrentSurfaceTexture::Lost => {
                    self.recreate_surface()?;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(String::from(
                        "Hybrid surface remained lost after recreation",
                    ));
                }
                CurrentSurfaceTexture::Validation => {
                    return Err(self
                        .take_device_failure()
                        .unwrap_or_else(|| String::from("Hybrid surface validation failed")));
                }
            };
            let view = texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = self.begin_frame(self.size, "TRust Vello Hybrid frame")?;
            if self.surface_copy_dst {
                self.ensure_window_target(self.size);
                let partial = damage
                    .filter(|_| self.retained_window_valid)
                    .and_then(|rect| raster_damage(scene, rect));
                if let Some(damage) = partial {
                    let damage_size = damage.scene.viewport.physical;
                    self.ensure_damage_target(damage_size);
                    let damage_view = self.damage_target.as_ref().unwrap().view.clone();
                    let hybrid_scene = self.build_scene(&damage.scene, &mut encoder)?;
                    self.render_to_view(&hybrid_scene, &damage_view, &mut encoder)?;
                    let damage_target = self.damage_target.as_ref().unwrap();
                    let window_target = self.window_target.as_ref().unwrap();
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &damage_target.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &window_target.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d {
                                x: damage.x,
                                y: damage.y,
                                z: 0,
                            },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: damage_size.width,
                            height: damage_size.height,
                            depth_or_array_layers: 1,
                        },
                    );
                } else {
                    let target_view = self.window_target.as_ref().unwrap().view.clone();
                    let hybrid_scene = self.build_scene(scene, &mut encoder)?;
                    self.render_to_view(&hybrid_scene, &target_view, &mut encoder)?;
                }
                let window_target = self.window_target.as_ref().unwrap();
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &window_target.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: self.size.width,
                        height: self.size.height,
                        depth_or_array_layers: 1,
                    },
                );
            } else {
                let hybrid_scene = self.build_scene(scene, &mut encoder)?;
                self.render_to_view(&hybrid_scene, &view, &mut encoder)?;
            }
            let submission = self.queue.submit([encoder.finish()]);
            if self.renderer.take_retired_image_atlas_textures() {
                self.atlas_retirements.schedule(submission, Instant::now());
            }
            // wl_surface.frame paces subsequent winit redraws. A completely
            // obscured Wayland surface may receive no frame callbacks; without
            // this notification we keep entering present on the UI thread,
            // where a FIFO Vulkan presenter can wait indefinitely for exposure.
            // Notify only after acquiring/rendering a frame we will present.
            if let Some(window) = &self.window {
                window.pre_present_notify();
            }
            self.queue.present(texture);
            if self.surface_copy_dst {
                self.retained_window_valid = true;
            }
            if reconfigure_after {
                self.configure_surface()?;
            }
            self.check_device()?;
            self.frame_incomplete = false;
            return Ok(PresentOutcome::Presented);
        }
        Err(String::from("could not acquire Hybrid surface"))
    }

    fn ensure_window_target(&mut self, size: PhysicalSize) {
        if self
            .window_target
            .as_ref()
            .is_some_and(|target| target.size == size)
        {
            return;
        }
        self.window_target = Some(self.create_window_target(
            "TRust Hybrid retained window",
            size,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
        ));
        self.retained_window_valid = false;
    }

    fn ensure_damage_target(&mut self, size: PhysicalSize) {
        if self
            .damage_target
            .as_ref()
            .is_some_and(|target| target.size == size)
        {
            return;
        }
        self.damage_target = Some(self.create_window_target(
            "TRust Hybrid damage",
            size,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        ));
    }

    fn create_window_target(
        &self,
        label: &'static str,
        size: PhysicalSize,
        usage: wgpu::TextureUsages,
    ) -> WindowTarget {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        WindowTarget {
            texture,
            view,
            size,
        }
    }

    pub fn render_rgba(&mut self, scene: &Scene) -> Result<OwnedRgbaFrame, String> {
        match catch_unwind(AssertUnwindSafe(|| self.render_rgba_inner(scene))) {
            Ok(result) => result,
            Err(payload) => Err(format!(
                "Vello Hybrid panicked during headless rendering: {}",
                panic_message(payload)
            )),
        }
    }

    fn render_rgba_inner(&mut self, scene: &Scene) -> Result<OwnedRgbaFrame, String> {
        self.check_device()?;
        let size = scene.viewport.physical;
        if size.is_empty() {
            return Err(String::from("cannot render an empty Hybrid framebuffer"));
        }
        ensure_device_size(&self.device, size)?;
        let mut encoder = self.begin_frame(size, "TRust Vello Hybrid headless frame")?;
        self.ensure_headless_target(size);
        let view = self.headless.as_ref().unwrap().view.clone();
        let hybrid_scene = self.build_scene(scene, &mut encoder)?;
        self.render_to_view(&hybrid_scene, &view, &mut encoder)?;
        let target = self.headless.as_ref().unwrap();
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &target.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.bytes_per_row),
                    rows_per_image: Some(size.height),
                },
            },
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.queue.submit([encoder.finish()]);
        let slice = target.readback.slice(..);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result.map_err(|error| error.to_string()));
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(GPU_WAIT_TIMEOUT),
            })
            .map_err(|error| format!("timed out waiting for Hybrid readback: {error}"))?;
        receiver
            .recv_timeout(GPU_WAIT_TIMEOUT)
            .map_err(|error| format!("Hybrid readback callback failed: {error}"))??;
        let mapped = slice
            .get_mapped_range()
            .map_err(|error| format!("could not access Hybrid readback: {error}"))?;
        self.rgba.clear();
        self.rgba
            .reserve(size.width as usize * size.height as usize * 4);
        for row in mapped.chunks_exact(target.bytes_per_row as usize) {
            for pixel in row[..size.width as usize * 4].as_chunks::<4>().0 {
                let alpha = pixel[3];
                let unpremultiply = |component: u8| {
                    if alpha == 0 {
                        0
                    } else {
                        ((u16::from(component) * 255 + u16::from(alpha) / 2) / u16::from(alpha))
                            .min(255) as u8
                    }
                };
                self.rgba.extend_from_slice(&[
                    unpremultiply(pixel[0]),
                    unpremultiply(pixel[1]),
                    unpremultiply(pixel[2]),
                    alpha,
                ]);
            }
        }
        drop(mapped);
        target.readback.unmap();
        self.check_device()?;
        self.frame_incomplete = false;
        Ok(OwnedRgbaFrame {
            size,
            pixels: self.rgba.clone(),
        })
    }

    fn ensure_headless_target(&mut self, size: PhysicalSize) {
        if self
            .headless
            .as_ref()
            .is_some_and(|target| target.size == size)
        {
            return;
        }
        let bytes_per_row = (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("TRust Hybrid headless target"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("TRust Hybrid readback"),
            size: u64::from(bytes_per_row) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.headless = Some(HeadlessTarget {
            texture,
            view,
            readback,
            bytes_per_row,
            size,
        });
    }

    fn render_to_view(
        &mut self,
        scene: &vello_gpu::Scene,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<(), String> {
        let render_size = RenderSize {
            width: scene.width(),
            height: scene.height(),
        };
        let key = (render_size.width, render_size.height);
        let depth = match &self.depth {
            Some((size, view)) if *size == key => view.clone(),
            _ => {
                let view =
                    vello_gpu::Renderer::create_depth_texture_view(&self.device, &render_size);
                self.depth = Some((key, view.clone()));
                view
            }
        };
        self.renderer
            .render(
                scene,
                &mut self.resources,
                &self.device,
                &self.queue,
                encoder,
                &render_size,
                view,
                Some(&depth),
                &self.texture_bindings,
                TargetInit::Clear(ClearSettings::Viewport {
                    color: vello_common::color::AlphaColor::TRANSPARENT,
                }),
            )
            .map_err(|error| format!("Vello Hybrid render failed: {error}"))
    }

    fn build_scene(
        &mut self,
        scene: &Scene,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<vello_gpu::Scene, String> {
        let size = scene.viewport.physical;
        let width = u16::try_from(size.width)
            .map_err(|_| format!("framebuffer width {} exceeds Vello limit", size.width))?;
        let height = u16::try_from(size.height)
            .map_err(|_| format!("framebuffer height {} exceeds Vello limit", size.height))?;
        self.frame_id = self.frame_id.wrapping_add(1);
        self.frame_images = super::frame_images::FrameImages::default();
        if let Some(video) = &mut self.video {
            video.release_idle(self.frame_id);
        }
        let live_images: HashSet<_> = scene
            .primitives
            .iter()
            .filter_map(|command| match command {
                DisplayCommand::Image { handle, .. } => Some(*handle),
                _ => None,
            })
            .collect();
        let stale: Vec<_> = self
            .images
            .keys()
            .copied()
            .filter(|key| {
                !live_images.contains(&key.handle) && !is_desktop_heart_image_handle(key.handle)
            })
            .collect();
        for key in stale {
            if let Some(CachedImage {
                source: ImageSource::OpaqueId { id, .. },
                ..
            }) = self.images.remove(&key)
            {
                self.renderer
                    .destroy_image(&mut self.resources, encoder, id);
            }
        }

        let mut target = vello_gpu::Scene::new(width, height);
        let device_transform = Affine::scale(scene.viewport.scale_factor.get());
        let mut transforms = vec![device_transform];
        let mut logical_transforms = vec![Affine2d::IDENTITY];
        let mut clips = RasterClips::new(CssRect::new(
            0.0,
            0.0,
            scene.viewport.css.width,
            scene.viewport.css.height,
        ));
        target.set_transform(device_transform);
        let mut open_layers: Vec<OpenLayer> = Vec::new();
        let base = EncodeBase {
            device: device_transform,
            logical: Affine2d::IDENTITY,
            bounds: CssRect::new(
                0.0,
                0.0,
                scene.viewport.css.width,
                scene.viewport.css.height,
            ),
            target: (u32::from(width), u32::from(height)),
        };
        // Effects run on the CPU reference renderer; keep it only while the
        // scene uses them.
        let uses_effects = scene.primitives.iter().any(|command| {
            matches!(command, DisplayCommand::PushLayer(layer)
                if layer.backdrop.is_some() || layer.needs_offscreen_filters())
        });
        if uses_effects {
            self.effects
                .get_or_insert_with(|| Box::new(VelloCpuRenderer::new()))
                .begin_effects_frame(self.frame_images.clone());
        } else {
            self.effects = None;
        }

        let mut skip_until = 0;
        for (index, command) in scene.primitives.iter().enumerate() {
            if index < skip_until {
                continue;
            }
            match command {
                DisplayCommand::Fill { shape, brush } => {
                    if shape_is_visible(
                        shape,
                        *logical_transforms.last().unwrap(),
                        clips.bounds(),
                        0.0,
                    ) {
                        apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                        set_brush(&mut target, brush);
                        target.set_fill_rule(shape_fill(shape));
                        target.fill_path(&shape_path(shape));
                        target.set_fill_rule(vello_common::peniko::Fill::NonZero);
                        target.reset_paint_transform();
                    }
                }
                DisplayCommand::Stroke {
                    shape,
                    brush,
                    style,
                } => {
                    if shape_is_visible(
                        shape,
                        *logical_transforms.last().unwrap(),
                        clips.bounds(),
                        style.width.max(0.0) / 2.0,
                    ) {
                        apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                        set_brush(&mut target, brush);
                        target.set_stroke(vello_stroke(style));
                        target.stroke_path(&shape_path(shape));
                        target.reset_paint_transform();
                    }
                }
                DisplayCommand::PushClip(shape) => {
                    clips.push(
                        shape,
                        *logical_transforms.last().unwrap(),
                        *transforms.last().unwrap(),
                    );
                }
                DisplayCommand::PopClip => {
                    if let Some((shape, at)) = clips.pop_applied() {
                        pop_clip_gpu(&mut target, shape, at, *transforms.last().unwrap());
                    }
                }
                DisplayCommand::PushTransform(transform) => {
                    let next = *transforms.last().unwrap() * vello_affine(*transform);
                    transforms.push(next);
                    target.set_transform(next);
                    let logical = logical_transforms.last().unwrap().then(*transform);
                    logical_transforms.push(logical);
                }
                DisplayCommand::PopTransform => {
                    if transforms.len() > 1 {
                        transforms.pop();
                    }
                    target.set_transform(*transforms.last().unwrap());
                    if logical_transforms.len() > 1 {
                        logical_transforms.pop();
                    }
                }
                DisplayCommand::PushLayer(layer) => {
                    let hidden = super::transparent_source_over(layer)
                        || clips.bounds().width <= 0.
                        || clips.bounds().height <= 0.
                        || layer.clip.is_some_and(|clip| {
                            !rect_is_visible(
                                clip,
                                *logical_transforms.last().unwrap(),
                                clips.bounds(),
                            )
                        });
                    let end = (hidden || layer.needs_offscreen_filters())
                        .then(|| super::clipped_layer_end(&scene.primitives, index))
                        .flatten();
                    if hidden && let Some(end) = end {
                        skip_until = end + 1;
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    let layer_device = *transforms.last().unwrap();
                    let layer_logical = *logical_transforms.last().unwrap();
                    // Mirrors the CPU reference, which also renders these
                    // effect pixels for this backend.
                    let backdrop = match (&layer.backdrop, self.effects.as_mut()) {
                        (Some(backdrop), Some(effects)) => {
                            let root = open_layers.iter().rev().find(|open| open.backdrop_root);
                            let (start, root_base, root_prelude) = match root {
                                Some(open) => (
                                    open.index + 1,
                                    EncodeBase {
                                        device: open.device,
                                        logical: open.logical,
                                        ..base
                                    },
                                    open.backdrop.clone(),
                                ),
                                None => (0, base, None),
                            };
                            effects
                                .backdrop_paint(
                                    scene,
                                    &scene.primitives[start..index],
                                    root_base,
                                    root_prelude.as_deref(),
                                    layer_device,
                                    backdrop,
                                    0,
                                )
                                .map(Arc::new)
                        }
                        _ => None,
                    };
                    if layer.needs_offscreen_filters()
                        && let Some(end) = end
                        && let Some(effects) = self.effects.as_mut()
                        && effects.can_render_effect(0)
                    {
                        let background = open_layers.last().map_or((0, base), |open| {
                            (
                                open.index + 1,
                                EncodeBase {
                                    device: open.device,
                                    logical: open.logical,
                                    ..base
                                },
                            )
                        });
                        if let Some(image) = effects.filtered_layer_image(
                            scene,
                            &scene.primitives,
                            (index, end),
                            layer,
                            (layer_device, layer_logical, base),
                            backdrop.as_deref(),
                            background,
                            0,
                        ) {
                            target.set_transform(layer_device);
                            target.push_layer(
                                layer.clip.map(rect_path).as_ref(),
                                Some(vello_blend(layer.blend, layer.compose)),
                                Some(layer.opacity.clamp(0.0, 1.0)),
                                None,
                                None,
                            );
                            paint_effect_gpu(&mut target, &image);
                            target.pop_layer();
                        }
                        skip_until = end + 1;
                        continue;
                    }
                    // Clip filter output to ancestor clips; see the CPU backend.
                    let mut clip_layers = 0;
                    let native: Vec<&super::CssFilter> = layer
                        .filters
                        .iter()
                        .filter(|filter| native_filter(filter))
                        .collect();
                    // Only an isolated source-over group composites the same
                    // inside an extra layer; masks and blend modes need the
                    // real backdrop.
                    if !native.is_empty()
                        && layer.compose == super::CompositeOperator::SourceOver
                        && layer.blend == super::BlendMode::Normal
                    {
                        for (shape, at) in clips.active() {
                            let Some(path) = native_clip_path(shape) else {
                                continue;
                            };
                            target.set_transform(at);
                            target.set_fill_rule(shape_fill(shape));
                            target.push_layer(Some(&path), None, None, None, None);
                            clip_layers += 1;
                        }
                        if clip_layers > 0 {
                            target.set_fill_rule(vello_common::peniko::Fill::NonZero);
                            target.set_transform(*transforms.last().unwrap());
                        }
                    }
                    target.push_layer(
                        layer.clip.map(rect_path).as_ref(),
                        Some(vello_blend(layer.blend, layer.compose)),
                        Some(layer.opacity.clamp(0.0, 1.0)),
                        None,
                        None,
                    );
                    for filter in native.iter().rev() {
                        target.push_layer(None, None, None, None, Some(vello_css_filter(filter)));
                    }
                    if let Some(backdrop) = &backdrop {
                        paint_backdrop_gpu(&mut target, backdrop, layer_device);
                    }
                    open_layers.push(OpenLayer {
                        index,
                        backdrop_root: layer.backdrop_root,
                        device: layer_device,
                        logical: layer_logical,
                        backdrop,
                        filter_layers: native.len(),
                        clip_layers,
                    });
                }
                DisplayCommand::PopLayer => {
                    let Some(open) = open_layers.pop() else {
                        continue;
                    };
                    for _ in 0..open.filter_layers {
                        target.pop_layer();
                    }
                    target.pop_layer();
                    for _ in 0..open.clip_layers {
                        target.pop_layer();
                    }
                }
                DisplayCommand::BeginSticky(_)
                | DisplayCommand::EndSticky
                | DisplayCommand::BeginScroll(_)
                | DisplayCommand::EndScroll
                | DisplayCommand::BeginFixed
                | DisplayCommand::EndFixed
                | DisplayCommand::BeginCssAnimation(_)
                | DisplayCommand::EndCssAnimation
                | DisplayCommand::BeginMarquee(_)
                | DisplayCommand::EndMarquee => {}
                DisplayCommand::Shadow {
                    shape,
                    color,
                    offset,
                    blur_radius,
                    spread,
                    inset: true,
                } => {
                    // Mirrors the CPU reference: `shape` is the padding box.
                    if !shape_is_visible(
                        shape,
                        *logical_transforms.last().unwrap(),
                        clips.bounds(),
                        0.0,
                    ) {
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    let hole = inset_shadow_hole(shape, *offset, *spread);
                    let std_dev = blur_radius.max(0.0) / 2.0;
                    let padding = shape_path(shape);
                    target.set_paint(vello_color(*color));
                    if let Some((rect, radius)) =
                        simple_rounded_rect(&hole).filter(|_| std_dev > 0.0)
                    {
                        target.push_layer(Some(&padding), None, None, None, None);
                        target.fill_path(&padding);
                        target.push_layer(None, Some(erase_blend()), None, None, None);
                        target.set_paint(vello_common::color::palette::css::BLACK);
                        target.fill_blurred_rounded_rect(&rect, radius, std_dev, false);
                        target.pop_layer();
                        target.pop_layer();
                    } else if let Some(filter) = shadow_blur(*blur_radius) {
                        // Mirrors the CPU reference's blurred shadow plane.
                        target.push_layer(None, None, None, None, None);
                        target.push_layer(None, None, None, None, Some(filter));
                        target.set_paint(vello_color(*color));
                        target.set_fill_rule(vello_common::peniko::Fill::EvenOdd);
                        target.fill_path(&outside_shape_path(&hole, shape, *blur_radius));
                        target.pop_layer();
                        target.push_layer(None, Some(erase_blend()), None, None, None);
                        target.set_paint(vello_common::color::palette::css::BLACK);
                        target.fill_path(&outside_shape_path(shape, shape, *blur_radius * 2.0));
                        target.set_fill_rule(vello_common::peniko::Fill::NonZero);
                        target.pop_layer();
                        target.pop_layer();
                    } else {
                        target.push_clip_path(&padding);
                        target.set_fill_rule(vello_common::peniko::Fill::EvenOdd);
                        target.fill_path(&inset_shadow_ring(shape, &hole));
                        target.set_fill_rule(vello_common::peniko::Fill::NonZero);
                        target.pop_clip();
                    }
                }
                DisplayCommand::Shadow {
                    shape,
                    color,
                    offset,
                    blur_radius,
                    spread,
                    inset: false,
                } => {
                    let expansion = spread.max(0.0) + blur_radius.max(0.0) * 2.0;
                    let shifted = offset_shape(shape, offset.x, offset.y, *spread);
                    if !shape_is_visible(
                        &shifted,
                        *logical_transforms.last().unwrap(),
                        clips.bounds(),
                        expansion,
                    ) {
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    target.set_paint(vello_color(*color));
                    if simple_rounded_rect(&shifted).is_none()
                        && let Some(filter) = shadow_blur(*blur_radius)
                    {
                        // Mirrors the CPU reference: any other shape is
                        // blurred as a Gaussian filter layer, then erased
                        // under the border box.
                        target.push_layer(None, None, None, None, None);
                        target.push_layer(None, None, None, None, Some(filter));
                        target.set_paint(vello_color(*color));
                        target.fill_path(&shape_path(&shifted));
                        target.pop_layer();
                        target.push_layer(None, Some(erase_blend()), None, None, None);
                        target.set_paint(vello_common::color::palette::css::BLACK);
                        target.fill_path(&shape_path(shape));
                        target.pop_layer();
                        target.pop_layer();
                        continue;
                    }
                    target.set_fill_rule(vello_common::peniko::Fill::EvenOdd);
                    target.push_clip_path(&outside_shape_path(shape, &shifted, expansion));
                    target.set_fill_rule(vello_common::peniko::Fill::NonZero);
                    if let Some((rect, radius)) = simple_rounded_rect(&shifted) {
                        target.fill_blurred_rounded_rect(
                            &rect,
                            radius,
                            blur_radius.max(0.0) / 2.0,
                            false,
                        );
                    } else {
                        target.fill_path(&shape_path(&shifted));
                    }
                    target.pop_clip();
                }
                DisplayCommand::HitRegion(_)
                | DisplayCommand::TouchScope(_)
                | DisplayCommand::ControlBorderBox { .. }
                | DisplayCommand::RangeControl { .. }
                | DisplayCommand::BeginTextareaText { .. }
                | DisplayCommand::EndTextareaText(_) => {}
                Primitive::FillRect { rect, color } => {
                    if rect_is_visible(*rect, *logical_transforms.last().unwrap(), clips.bounds()) {
                        apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                        target.set_paint(vello_color(*color));
                        target.fill_rect(&vello_rect(*rect));
                    }
                }
                Primitive::FillPolygon { points, color } => {
                    let Some(first) = points.first() else {
                        continue;
                    };
                    let bounds = point_bounds(points.iter().copied()).unwrap_or_default();
                    if !rect_is_visible(bounds, *logical_transforms.last().unwrap(), clips.bounds())
                    {
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    let mut path = BezPath::new();
                    path.move_to((f64::from(first.x), f64::from(first.y)));
                    for point in &points[1..] {
                        path.line_to((f64::from(point.x), f64::from(point.y)));
                    }
                    path.close_path();
                    target.set_paint(vello_color(*color));
                    target.fill_path(&path);
                }
                Primitive::GlyphRun {
                    origin,
                    shaped,
                    color,
                    decoration,
                    shadows,
                    clip,
                    ..
                } => {
                    if !rect_is_visible(
                        CssRect::new(
                            origin.x,
                            origin.y,
                            shaped.advance.max(1.0),
                            shaped.line_height.max(1.0),
                        ),
                        *logical_transforms.last().unwrap(),
                        clips.bounds(),
                    ) {
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    if let Some(clip) = clip {
                        target.push_clip_path(&rect_path(*clip));
                    }
                    for shadow in shadows.iter().rev() {
                        let shadow_origin =
                            CssPoint::new(origin.x + shadow.offset.x, origin.y + shadow.offset.y);
                        let blurred = text_shadow_blur(shadow);
                        if let Some(filter) = &blurred {
                            target.push_layer(None, None, None, None, Some(filter.clone()));
                        }
                        target.set_paint(vello_color(shadow.color));
                        paint_glyphs(
                            &mut target,
                            &mut self.resources,
                            shadow_origin,
                            shaped,
                            None,
                        );
                        paint_decorations(
                            &mut target,
                            shadow_origin,
                            shaped,
                            decoration,
                            *transforms.last().unwrap(),
                        );
                        if blurred.is_some() {
                            target.pop_layer();
                        }
                    }
                    target.set_paint(vello_color(*color));
                    paint_glyphs(
                        &mut target,
                        &mut self.resources,
                        *origin,
                        shaped,
                        Some(*color),
                    );
                    target.set_paint(vello_color(decoration.color));
                    paint_decorations(
                        &mut target,
                        *origin,
                        shaped,
                        decoration,
                        *transforms.last().unwrap(),
                    );
                    if clip.is_some() {
                        target.pop_clip();
                    }
                }
                Primitive::Image {
                    rect,
                    handle,
                    source_rect,
                    fit,
                    sampling,
                    clip,
                    ..
                } => {
                    if !rect_is_visible(*rect, *logical_transforms.last().unwrap(), clips.bounds())
                    {
                        continue;
                    }
                    apply_clips(&mut target, &mut clips, *transforms.last().unwrap());
                    if let Some(clip) = clip {
                        target.push_clip_path(&rect_path(*clip));
                    }
                    self.paint_image(
                        scene,
                        &mut target,
                        encoder,
                        *handle,
                        *rect,
                        *source_rect,
                        *fit,
                        *sampling,
                        transforms.last().unwrap().as_coeffs(),
                    )?;
                    if clip.is_some() {
                        target.pop_clip();
                    }
                }
            }
        }
        Ok(target)
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_image(
        &mut self,
        scene: &Scene,
        target: &mut vello_gpu::Scene,
        encoder: &mut wgpu::CommandEncoder,
        handle: ImageHandle,
        rect: CssRect,
        source_rect: Option<CssRect>,
        fit: ImageFit,
        sampling: ImageSampling,
        transform: [f64; 6],
    ) -> Result<(), String> {
        if let Some(painted) = self.paint_video_frame(
            scene,
            target,
            encoder,
            handle,
            rect,
            source_rect,
            fit,
            sampling,
        ) {
            return painted;
        }
        let (resource, store_revision) = self
            .frame_images
            .image(scene, handle)
            .map_or((None, None), |(image, revision)| {
                (Some(image), Some(revision))
            });
        if resource.is_none() {
            // The retained atlas entry belongs to an older sample. Treat a
            // missing current bitmap like a fresh renderer, and leave the
            // old slot to ordinary eviction so queued draws remain valid.
            target.set_paint(vello_color(PaintColor::Muted));
            target.fill_rect(&vello_rect(rect));
            return Ok(());
        }
        let svg_size = resource
            .as_ref()
            .filter(|image| image.svg_source.is_some())
            .map(|image| {
                crate::img::SvgRasterSize::new(image.width, image.height, rect, fit, transform)
            });
        let key = ImageCacheKey::new(handle, store_revision.unwrap_or(0), svg_size);
        let changed = self
            .images
            .get(&key)
            .is_some_and(|image| store_revision.is_some_and(|revision| revision != image.revision));
        if changed {
            // SVG revisions/sizes have separate immutable cache entries.
            // Bitmap animations can update their stable atlas slot in place.
            let replacement = store_revision
                .zip(resource.clone())
                .and_then(|(revision, image)| {
                    let upload_limit = HYBRID_IMAGE_ATLAS_LIMIT
                        .min(self.device.limits().max_texture_dimension_2d)
                        .min(u32::from(u16::MAX));
                    let natural = (image.width, image.height);
                    hybrid_image_pixels(&image, upload_limit).map(|(width, height, pixels)| {
                        (revision, image, natural, width, height, pixels)
                    })
                });
            let updated_in_place =
                if let Some((revision, image, natural, width, height, pixels)) = replacement {
                    let cached_id = self.images.get(&key).and_then(|cached| {
                        if (cached.upload_width, cached.upload_height)
                            != (u32::from(width), u32::from(height))
                        {
                            return None;
                        }
                        match cached.source {
                            ImageSource::OpaqueId { id, .. } => Some(id),
                            _ => None,
                        }
                    });
                    if let Some(id) = cached_id {
                        let pixmap = premultiplied_pixmap(pixels, width, height, image.has_alpha);
                        if self.renderer.update_image(
                            &self.resources,
                            &self.device,
                            &self.queue,
                            encoder,
                            id,
                            &pixmap,
                        ) {
                            let cached = self.images.get_mut(&key).unwrap();
                            cached.width = natural.0;
                            cached.height = natural.1;
                            cached.source =
                                ImageSource::opaque_id_with_transparency_hint(id, image.has_alpha);
                            cached.revision = revision;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
            if !updated_in_place
                && let Some(CachedImage {
                    source: ImageSource::OpaqueId { id, .. },
                    ..
                }) = self.images.remove(&key)
            {
                // FrameImages samples a single bitmap revision per frame,
                // and SVG revisions have separate keys. This slot belongs
                // to a previous frame. Record its clear even if the new
                // pixels are invalid, before any upload that reuses it.
                self.renderer
                    .destroy_image(&mut self.resources, encoder, id);
            }
        }
        if !self.images.contains_key(&key) && !self.make_room_for_image(encoder) {
            target.set_paint(vello_color(PaintColor::Muted));
            target.fill_rect(&vello_rect(rect));
            return Ok(());
        }
        if !self.images.contains_key(&key)
            && let Some(revision) = store_revision
            && let Some(image) = resource
        {
            let natural = (image.width, image.height);
            let raster = svg_size
                .zip(image.svg_source.as_ref())
                .and_then(|(size, source)| size.rasterize(source).ok());
            let image = raster.unwrap_or(image);
            let upload_limit = HYBRID_IMAGE_ATLAS_LIMIT
                .min(self.device.limits().max_texture_dimension_2d)
                .min(u32::from(u16::MAX));
            let Some((width, height, pixels)) = hybrid_image_pixels(&image, upload_limit) else {
                target.set_paint(vello_color(PaintColor::Muted));
                target.fill_rect(&vello_rect(rect));
                return Ok(());
            };
            let pixmap = premultiplied_pixmap(pixels, width, height, image.has_alpha);
            let id = self.renderer.upload_image(
                &mut self.resources,
                &self.device,
                &self.queue,
                encoder,
                &pixmap,
            );
            self.images.insert(
                key,
                CachedImage {
                    source: ImageSource::opaque_id_with_transparency_hint(id, image.has_alpha),
                    upload_width: u32::from(width),
                    upload_height: u32::from(height),
                    width: natural.0,
                    height: natural.1,
                    revision,
                    last_used_frame: self.frame_id,
                },
            );
        }
        self.fill_cached_image(target, key, rect, source_rect, fit, sampling);
        Ok(())
    }

    /// Make room in the image cache for one more registered image by
    /// releasing the least recently drawn one not drawn this frame; false
    /// when every image is in use.
    fn make_room_for_image(&mut self, encoder: &mut wgpu::CommandEncoder) -> bool {
        if self.images.len() < MAX_REGISTERED_IMAGES {
            return true;
        }
        let victim = self
            .images
            .iter()
            .filter(|(key, image)| {
                !is_desktop_heart_image_handle(key.handle) && image.last_used_frame != self.frame_id
            })
            .min_by_key(|(_, image)| image.last_used_frame)
            .map(|(key, _)| *key);
        if let Some(victim) = victim
            && let Some(CachedImage {
                source: ImageSource::OpaqueId { id, .. },
                ..
            }) = self.images.remove(&victim)
        {
            self.renderer
                .destroy_image(&mut self.resources, encoder, id);
            true
        } else {
            false
        }
    }

    /// A video element's current frame, converted on the GPU from its
    /// Y'CbCr planes into its atlas slot (`video_gpu`), then drawn as an
    /// image. `None` when the converter does not take the frame: the CPU
    /// conversion (`Scene::image`) presents it instead.
    #[allow(clippy::too_many_arguments)]
    fn paint_video_frame(
        &mut self,
        scene: &Scene,
        target: &mut vello_gpu::Scene,
        encoder: &mut wgpu::CommandEncoder,
        handle: ImageHandle,
        rect: CssRect,
        source_rect: Option<CssRect>,
        fit: ImageFit,
        sampling: ImageSampling,
    ) -> Option<Result<(), String>> {
        let surface = handle.video_surface()?;
        let (frame, serial) = self.frame_images.video(scene, handle)?;
        let key = ImageCacheKey::from(handle);
        let upload_limit = HYBRID_IMAGE_ATLAS_LIMIT
            .min(self.device.limits().max_texture_dimension_2d)
            .min(u32::from(u16::MAX));
        let (width, height) = bounded_image_dimensions(frame.width, frame.height, upload_limit)?;
        let size = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
        if self
            .images
            .get(&key)
            .is_none_or(|cached| cached.revision != serial)
        {
            let device = &self.device;
            let converter = self
                .video
                .get_or_insert_with(|| VideoConverter::new(device));
            let prepared =
                converter.prepare(&self.device, encoder, surface, &frame, size, self.frame_id)?;
            let writer = converter.writer(&prepared);
            // A same-sized frame converts into its retained slot.
            let in_place = match self.images.get(&key) {
                Some(CachedImage {
                    source: ImageSource::OpaqueId { id, .. },
                    upload_width,
                    upload_height,
                    ..
                }) if (*upload_width, *upload_height) == (width, height) => {
                    self.renderer.update_image(
                        &self.resources,
                        &self.device,
                        &self.queue,
                        encoder,
                        *id,
                        &writer,
                    )
                }
                _ => false,
            };
            if !in_place {
                if let Some(CachedImage {
                    source: ImageSource::OpaqueId { id, .. },
                    ..
                }) = self.images.remove(&key)
                {
                    self.renderer
                        .destroy_image(&mut self.resources, encoder, id);
                }
                if !self.make_room_for_image(encoder) {
                    return None;
                }
                let converter = self.video.as_ref()?;
                let writer = converter.writer(&prepared);
                let id = self.renderer.upload_image(
                    &mut self.resources,
                    &self.device,
                    &self.queue,
                    encoder,
                    &writer,
                );
                self.images.insert(
                    key,
                    CachedImage {
                        source: ImageSource::opaque_id_with_transparency_hint(id, false),
                        upload_width: width,
                        upload_height: height,
                        width: frame.width,
                        height: frame.height,
                        revision: serial,
                        last_used_frame: self.frame_id,
                    },
                );
            }
            if let Some(cached) = self.images.get_mut(&key) {
                cached.width = frame.width;
                cached.height = frame.height;
                cached.revision = serial;
            }
        }
        self.fill_cached_image(target, key, rect, source_rect, fit, sampling);
        Some(Ok(()))
    }

    /// Draw the cached image `key` over `rect` as `fit` places it.
    fn fill_cached_image(
        &mut self,
        target: &mut vello_gpu::Scene,
        key: ImageCacheKey,
        rect: CssRect,
        source_rect: Option<CssRect>,
        fit: ImageFit,
        sampling: ImageSampling,
    ) {
        let Some(image) = self.images.get_mut(&key) else {
            target.set_paint(vello_color(PaintColor::Muted));
            target.fill_rect(&vello_rect(rect));
            return;
        };
        image.last_used_frame = self.frame_id;
        let iw = image.width as f32;
        let ih = image.height as f32;
        let sx = rect.width / iw;
        let sy = rect.height / ih;
        let scale = match fit {
            ImageFit::Fill => None,
            ImageFit::Contain => Some(sx.min(sy)),
            ImageFit::Cover => Some(sx.max(sy)),
            ImageFit::None => Some(1.0),
            ImageFit::ScaleDown => Some(1.0f32.min(sx.min(sy))),
        };
        let (scale_x, scale_y) = scale.map_or((sx, sy), |scale| (scale, scale));
        let mut drawn_width = iw * scale_x;
        let mut drawn_height = ih * scale_y;
        let mut x = rect.x + (rect.width - drawn_width) / 2.0;
        let mut y = rect.y + (rect.height - drawn_height) / 2.0;
        let mut painted = Rect::new(
            f64::from(x),
            f64::from(y),
            f64::from(x + drawn_width),
            f64::from(y + drawn_height),
        );
        // A source crop (in natural image pixels) is stretched over `rect`:
        // border-image slices and sprite regions.
        if let Some(source) = source_rect.filter(|source| source.width > 0.0 && source.height > 0.0)
        {
            let (sx, sy) = (rect.width / source.width, rect.height / source.height);
            drawn_width = iw * sx;
            drawn_height = ih * sy;
            x = rect.x - source.x * sx;
            y = rect.y - source.y * sy;
            painted = vello_rect(rect);
        }
        let sampler = ImageSampler::new().with_quality(match sampling {
            ImageSampling::Nearest => ImageQuality::Low,
            ImageSampling::Smooth => ImageQuality::Medium,
        });
        target.set_paint(ImageBrush {
            image: image.source.clone(),
            sampler,
        });
        target.set_paint_transform(
            Affine::translate((f64::from(x), f64::from(y)))
                * Affine::scale_non_uniform(
                    f64::from(drawn_width / image.upload_width as f32),
                    f64::from(drawn_height / image.upload_height as f32),
                ),
        );
        if fit == ImageFit::Cover {
            target.push_clip_path(&rect_path(rect));
        }
        target.fill_rect(&painted);
        if fit == ImageFit::Cover {
            target.pop_clip();
        }
        target.reset_paint_transform();
    }

    fn acquire_surface(&self) -> Result<CurrentSurfaceTexture, String> {
        self.surface
            .as_ref()
            .map(wgpu::Surface::get_current_texture)
            .ok_or_else(|| String::from("Hybrid surface is suspended"))
    }

    fn configure_surface(&self) -> Result<(), String> {
        let surface = self
            .surface
            .as_ref()
            .ok_or_else(|| String::from("Hybrid surface is unavailable"))?;
        let config = self
            .surface_config
            .as_ref()
            .ok_or_else(|| String::from("Hybrid surface has no configuration"))?;
        if !self.size.is_empty() {
            surface.configure(&self.device, config);
        }
        Ok(())
    }

    fn recreate_surface(&mut self) -> Result<(), String> {
        let window = self
            .window
            .as_ref()
            .cloned()
            .ok_or_else(|| String::from("Hybrid window is unavailable"))?;
        self.surface = Some(
            self.instance
                .create_surface(window)
                .map_err(|error| format!("could not recreate lost Hybrid surface: {error}"))?,
        );
        self.configure_surface()
    }

    fn check_device(&mut self) -> Result<(), String> {
        if let Some(error) = self.take_device_failure() {
            self.frame_incomplete = true;
            Err(error)
        } else {
            Ok(())
        }
    }

    fn take_device_failure(&self) -> Option<String> {
        self.device_failure
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.device_lost.lock().unwrap().clone())
    }
}

impl RasterBackend for VelloHybridRenderer {
    fn render<'a>(&'a mut self, scene: &Scene) -> Result<RasterFrame<'a>, String> {
        let frame = self.render_rgba(scene)?;
        self.presented.clear();
        self.presented.reserve(frame.pixels.len() / 4);
        self.presented
            .extend(frame.pixels.as_chunks::<4>().0.iter().map(|pixel| {
                u32::from(pixel[0]) << 16 | u32::from(pixel[1]) << 8 | u32::from(pixel[2])
            }));
        Ok(RasterFrame {
            size: frame.size,
            pixels: &self.presented,
        })
    }
}

struct HybridAdapter {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    presentation: Option<(wgpu::Surface<'static>, Arc<Window>)>,
}

impl HybridAdapter {
    async fn request(
        backends: wgpu::Backends,
        window: Option<&Arc<Window>>,
        display: Option<&OwnedDisplayHandle>,
    ) -> Result<Self, String> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        // EGL uses the platform display when choosing a presentation config.
        // The event-loop handle can outlive the first window and its surface.
        if backends.contains(wgpu::Backends::GL)
            && let Some(display) = display
        {
            descriptor = descriptor.with_display_handle(Box::new(display.clone()));
        }
        let instance = crate::native_gpu::initialize(|| {
            // Some EGL drivers return no display without an EGL error, which
            // the loader wrapper turns into a panic during initialization.
            catch_unwind(AssertUnwindSafe(|| wgpu::Instance::new(descriptor)))
        })
        .map_err(|payload| {
            format!(
                "could not initialize Hybrid backends {backends:?}: {}",
                panic_message(payload)
            )
        })?;
        let presentation = window
            .map(|window| {
                instance
                    .create_surface(Arc::clone(window))
                    .map(|surface| (surface, Arc::clone(window)))
            })
            .transpose()
            .map_err(|error| {
                format!("could not create Hybrid surface with {backends:?}: {error}")
            })?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: presentation.as_ref().map(|(surface, _)| surface),
                apply_limit_buckets: false,
            })
            .await
            .map_err(|error| format!("no compatible Hybrid adapter with {backends:?}: {error}"))?;
        Ok(Self {
            instance,
            adapter,
            presentation,
        })
    }

    async fn open(self) -> Result<VelloHybridRenderer, String> {
        let backend = self.adapter.get_info().backend;
        let (device, queue) = request_device(&self.adapter)
            .await
            .map_err(|error| format!("{backend:?}: {error}"))?;
        let gpu = HybridDevice::new(self.instance, self.adapter, device, queue);
        let mut renderer = match self.presentation {
            Some((surface, window)) => VelloHybridRenderer::for_surface(gpu, surface, window),
            None => VelloHybridRenderer::from_device(
                gpu,
                TextureFormat::Rgba8Unorm,
                PhysicalSize::new(1, 1),
                None,
                None,
                None,
                false,
            ),
        }
        .map_err(|error| format!("{backend:?}: {error}"))?;
        renderer
            .check_device()
            .map_err(|error| format!("{backend:?}: {error}"))?;
        Ok(renderer)
    }

    fn device_type(&self) -> wgpu::DeviceType {
        self.adapter.get_info().device_type
    }
}

fn adapter_preference(device_type: wgpu::DeviceType) -> u8 {
    // Match wgpu-core's HighPerformance ordering when choosing between
    // adapters reported by separate instances.
    match device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::Other => 2,
        wgpu::DeviceType::VirtualGpu => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

async fn request_hybrid_renderer(
    window: Option<&Arc<Window>>,
    display: Option<&OwnedDisplayHandle>,
) -> Result<VelloHybridRenderer, String> {
    let enabled = wgpu::Instance::enabled_backend_features();
    if enabled.is_empty() {
        return Err("no Hybrid backends enabled in wgpu".into());
    }
    let primary_backends = enabled & wgpu::Backends::PRIMARY;
    let secondary_backends = enabled - primary_backends;
    if primary_backends.is_empty() || secondary_backends.is_empty() {
        return HybridAdapter::request(enabled, window, display)
            .await?
            .open()
            .await;
    }

    // EGL probing opens a driver context. Defer it when a primary hardware
    // adapter wins wgpu's ordering, since GLES reports at most IntegratedGpu
    // and the primary backends win ties. Keep a successful software or
    // virtual candidate for comparison without probing primary backends twice.
    let primary = match HybridAdapter::request(primary_backends, window, display).await {
        Ok(candidate)
            if matches!(
                candidate.device_type(),
                wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
            ) =>
        {
            match candidate.open().await {
                Ok(renderer) => return Ok(renderer),
                Err(error) => Err(error),
            }
        }
        result => result,
    };
    let secondary = HybridAdapter::request(secondary_backends, window, display).await;
    let (first, second) = match (&primary, &secondary) {
        (Ok(primary_adapter), Ok(secondary_adapter))
            if adapter_preference(secondary_adapter.device_type())
                < adapter_preference(primary_adapter.device_type()) =>
        {
            (secondary, primary)
        }
        _ => (primary, secondary),
    };
    let open = async |candidate: Result<HybridAdapter, String>| candidate?.open().await;
    match open(first).await {
        Ok(renderer) => Ok(renderer),
        Err(first_error) => open(second)
            .await
            .map_err(|second_error| format!("{first_error}. {second_error}")),
    }
}

async fn request_device(adapter: &wgpu::Adapter) -> Result<(wgpu::Device, wgpu::Queue), String> {
    adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("TRust Vello Hybrid device"),
            required_features: wgpu::Features::empty(),
            // Start with small GPU and staging blocks for light pages. wgpu
            // can grow the pools or allocate large resources individually.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        })
        .await
        .map_err(|error| format!("could not create Hybrid device: {error}"))
}

fn preferred_surface_format(formats: &[TextureFormat]) -> Option<TextureFormat> {
    // Hybrid and the CPU reference both produce display-referred sRGB channel
    // values. Prefer a non-sRGB swapchain view to avoid applying a second
    // transfer function; BGRA is the guaranteed native desktop format.
    [TextureFormat::Bgra8Unorm, TextureFormat::Rgba8Unorm]
        .into_iter()
        .find(|format| formats.contains(format))
        .or_else(|| formats.first().copied())
}

fn vello_extent(pixels: u32) -> Result<u16, String> {
    u16::try_from(pixels.max(1))
        .map_err(|_| format!("framebuffer extent {pixels} exceeds Vello's 16-bit scene limit"))
}

fn ensure_device_size(device: &wgpu::Device, size: PhysicalSize) -> Result<(), String> {
    if size.width > u16::MAX as u32 || size.height > u16::MAX as u32 {
        return Err(format!(
            "framebuffer {}x{} exceeds Vello's 16-bit scene limit",
            size.width, size.height
        ));
    }
    let limit = device.limits().max_texture_dimension_2d;
    if size.width > limit || size.height > limit {
        return Err(format!(
            "framebuffer {}x{} exceeds GPU texture limit {limit}",
            size.width, size.height
        ));
    }
    Ok(())
}

fn physical_size(width: u32, height: u32) -> PhysicalSize {
    PhysicalSize::new(width, height)
}

fn bounded_image_dimensions(width: u32, height: u32, limit: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || limit == 0 {
        return None;
    }
    if width <= limit && height <= limit {
        return Some((width, height));
    }
    if width >= height {
        let scaled_height =
            (u64::from(height) * u64::from(limit) + u64::from(width) / 2) / u64::from(width);
        Some((limit, scaled_height.max(1) as u32))
    } else {
        let scaled_width =
            (u64::from(width) * u64::from(limit) + u64::from(height) / 2) / u64::from(height);
        Some((scaled_width.max(1) as u32, limit))
    }
}

fn hybrid_image_pixels(image: &ImageResource, limit: u32) -> Option<(u16, u16, Vec<u8>)> {
    let expected = usize::try_from(image.width)
        .ok()
        .and_then(|width| {
            usize::try_from(image.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(image.rgba.len()) {
        return None;
    }
    let (upload_width, upload_height) = bounded_image_dimensions(image.width, image.height, limit)?;
    let pixels = if (upload_width, upload_height) == (image.width, image.height) {
        premultiply_rgba(&image.rgba)
    } else {
        let source = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
            image.width,
            image.height,
            image.rgba.as_ref(),
        )?;
        let resized = image::imageops::resize(
            &source,
            upload_width,
            upload_height,
            image::imageops::FilterType::Triangle,
        );
        premultiply_rgba(resized.as_raw())
    };
    Some((
        u16::try_from(upload_width).ok()?,
        u16::try_from(upload_height).ok()?,
        pixels,
    ))
}

/// Mirrors `vello_cpu::paint_backdrop_cpu`.
fn paint_backdrop_gpu(
    target: &mut vello_gpu::Scene,
    backdrop: &BackdropPaint,
    layer_device: Affine,
) {
    target.set_transform(layer_device);
    target.set_paint(ImageBrush {
        image: ImageSource::Pixmap(Arc::clone(&backdrop.pixmap)),
        sampler: ImageSampler::new().with_quality(ImageQuality::Medium),
    });
    target.set_paint_transform(backdrop.local_from_pixmap);
    target.set_fill_rule(shape_fill(&backdrop.shape));
    target.fill_path(&shape_path(&backdrop.shape));
    target.set_fill_rule(vello_common::peniko::Fill::NonZero);
    target.reset_paint_transform();
}

/// Mirrors `vello_cpu::paint_effect_cpu`.
fn paint_effect_gpu(target: &mut vello_gpu::Scene, image: &EffectImage) {
    target.set_paint(ImageBrush {
        image: ImageSource::Pixmap(Arc::clone(&image.pixmap)),
        sampler: ImageSampler::new().with_quality(ImageQuality::Medium),
    });
    target.set_paint_transform(image.local_from_pixmap);
    target.fill_rect(&image.local_rect);
    target.reset_paint_transform();
}

/// Mirrors `vello_cpu::fill_coverage_cpu`.
fn fill_coverage_gpu(target: &mut vello_gpu::Scene, geometry: &super::ClipGeometry) {
    use super::ClipGeometry;
    match geometry {
        ClipGeometry::Path { elements, evenodd } => {
            target.set_fill_rule(if *evenodd {
                vello_common::peniko::Fill::EvenOdd
            } else {
                vello_common::peniko::Fill::NonZero
            });
            target.set_paint(vello_common::color::palette::css::BLACK);
            target.fill_path(&shape_path(&super::PaintShape::Path(elements.clone())));
        }
        ClipGeometry::Union(parts) => {
            for part in parts {
                fill_coverage_gpu(target, part);
            }
        }
        ClipGeometry::Intersection(parts) => {
            let Some((first, rest)) = parts.split_first() else {
                return;
            };
            target.push_layer(None, None, None, None, None);
            fill_coverage_gpu(target, first);
            for part in rest {
                target.push_layer(None, Some(destination_in()), None, None, None);
                fill_coverage_gpu(target, part);
                target.pop_layer();
            }
            target.pop_layer();
        }
    }
}

/// Mirrors `vello_cpu::pop_clip_cpu`.
fn pop_clip_gpu(
    target: &mut vello_gpu::Scene,
    shape: &super::PaintShape,
    at: Affine,
    current: Affine,
) {
    match shape {
        super::PaintShape::Geometry(geometry) if geometry.single_path().is_none() => {
            target.set_transform(at);
            target.push_layer(None, Some(destination_in()), None, None, None);
            fill_coverage_gpu(target, geometry);
            target.pop_layer();
            target.pop_layer();
            target.set_fill_rule(vello_common::peniko::Fill::NonZero);
            target.set_transform(current);
        }
        _ => target.pop_clip(),
    }
}

fn apply_clips(target: &mut vello_gpu::Scene, clips: &mut RasterClips<'_>, transform: Affine) {
    if clips.apply(|shape, at| match native_clip_path(shape) {
        Some(path) => {
            target.set_transform(at);
            target.set_fill_rule(shape_fill(shape));
            target.push_clip_path(&path);
        }
        None => target.push_layer(None, None, None, None, None),
    }) {
        target.set_fill_rule(vello_common::peniko::Fill::NonZero);
        target.set_transform(transform);
    }
}

fn set_brush(target: &mut vello_gpu::Scene, brush: &PaintBrush) {
    match brush {
        PaintBrush::Solid(color) => target.set_paint(vello_color(*color)),
        PaintBrush::LinearGradient {
            start,
            end,
            stops,
            interpolation,
            repeat,
        } => {
            let stops = vello_stops(stops);
            target.set_paint(
                vello_common::peniko::Gradient::new_linear(
                    (f64::from(start.x), f64::from(start.y)),
                    (f64::from(end.x), f64::from(end.y)),
                )
                .with_extend(gradient_extend(*repeat))
                .with_interpolation_cs(interpolation.space)
                .with_hue_direction(interpolation.hue)
                .with_stops(stops.as_slice()),
            );
        }
        PaintBrush::RadialGradient {
            center,
            start_radius,
            radius,
            aspect,
            stops,
            interpolation,
            repeat,
        } => {
            let stops = vello_stops(stops);
            target.set_paint_transform(radial_aspect_transform(*center, *aspect));
            target.set_paint(
                radial_gradient(*center, *start_radius, *radius)
                    .with_extend(gradient_extend(*repeat))
                    .with_interpolation_cs(interpolation.space)
                    .with_hue_direction(interpolation.hue)
                    .with_stops(stops.as_slice()),
            );
        }
        PaintBrush::ConicGradient {
            center,
            rotation,
            start_angle,
            end_angle,
            stops,
            interpolation,
            repeat,
        } => {
            let stops = vello_stops(stops);
            target.set_paint_transform(conic_transform(*center, *rotation));
            target.set_paint(
                vello_common::peniko::Gradient::new_sweep(
                    (f64::from(center.x), f64::from(center.y)),
                    *start_angle,
                    *end_angle,
                )
                .with_extend(gradient_extend(*repeat))
                .with_interpolation_cs(interpolation.space)
                .with_hue_direction(interpolation.hue)
                .with_stops(stops.as_slice()),
            );
        }
    }
}

fn paint_glyphs(
    target: &mut vello_gpu::Scene,
    resources: &mut Resources,
    origin: CssPoint,
    shaped: &crate::text::ShapedText,
    color: Option<PaintColor>,
) {
    for run in &shaped.runs {
        if let Some(default) = color {
            target.set_paint(vello_color(
                run.color
                    .map_or(default, |[r, g, b]| PaintColor::Rgba(r, g, b, 255)),
            ));
        }
        let has_missing_character = std::cell::Cell::new(false);
        let glyphs = || {
            run.glyphs.iter().map(|glyph| {
                if glyph.is_missing_character() {
                    has_missing_character.set(true);
                }
                glifo::Glyph {
                    id: glyph.id,
                    x: origin.x + glyph.x,
                    y: origin.y + glyph.y,
                }
            })
        };
        let skew = run.synthetic_oblique_skew();
        let mut fill = target
            .glyph_run(resources, run.font.data())
            .font_size(run.font_size)
            .hinting_mode(super::vello_cpu::TEXT_HINTING_MODE)
            .normalized_coords(&run.normalized_coords);
        if let Some(skew) = skew {
            fill = fill.glyph_transform(Affine::skew(skew, 0.0));
        }
        // Unrenderable glyphs are skipped; the rest of the run paints.
        let _ = fill.fill_glyphs(glyphs());
        if run.synth_bold {
            target.set_stroke(super::vello_cpu::synthetic_bold_stroke(run.font_size));
            let mut stroke = target
                .glyph_run(resources, run.font.data())
                .font_size(run.font_size)
                .hinting_mode(super::vello_cpu::TEXT_HINTING_MODE)
                .normalized_coords(&run.normalized_coords);
            if let Some(skew) = skew {
                stroke = stroke.glyph_transform(Affine::skew(skew, 0.0));
            }
            let _ = stroke.stroke_glyphs(glyphs());
        }
        if has_missing_character.get()
            && let Some(path) = super::vello_cpu::missing_glyph_path(run, origin)
        {
            target.fill_path(&path);
        }
    }
}

fn paint_decorations(
    target: &mut vello_gpu::Scene,
    origin: CssPoint,
    shaped: &crate::text::ShapedText,
    decoration: &crate::render::TextDecorationPaint,
    transform: Affine,
) {
    for (stroke, path) in decoration_strokes(origin, shaped, decoration, transform) {
        if let Some(stroke) = stroke {
            target.set_stroke(stroke);
            target.stroke_path(&path);
        } else {
            target.fill_path(&path);
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| String::from("unknown panic payload"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_atlas_retirement_releases_a_texture_without_another_submit() {
        let Ok(renderer) = futures::executor::block_on(VelloHybridRenderer::new_headless()) else {
            eprintln!("GPU retirement regression not exercised: no Hybrid adapter");
            return;
        };
        let device = &renderer.device;
        let now = Instant::now();
        assert_eq!(renderer.poll_atlas_retirement(now), None);

        let label = "Retired image atlas test texture";
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 512,
                height: 512,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let allocation_exists = |report: wgpu::AllocatorReport| {
            report.allocations.iter().any(|entry| entry.name == label)
        };
        let has_report = device
            .generate_allocator_report()
            .is_some_and(allocation_exists);
        renderer.queue.write_texture(
            texture.as_image_copy(),
            &[255; 4],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: None,
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let submission = renderer.queue.submit([]);
        drop(texture);

        let now = Instant::now();
        let first_poll = now + ATLAS_RETIREMENT_FIRST_POLL;
        renderer.atlas_retirements.schedule(submission.clone(), now);
        renderer
            .atlas_retirements
            .schedule(submission, now + Duration::from_millis(1));
        assert_eq!(renderer.poll_atlas_retirement(now), Some(first_poll));
        while let Some(next) = renderer.poll_atlas_retirement(Instant::now()) {
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        if has_report {
            assert!(
                !device
                    .generate_allocator_report()
                    .is_some_and(allocation_exists),
                "the retired atlas still has live GPU memory"
            );
        }
        assert_eq!(renderer.poll_atlas_retirement(Instant::now()), None);
    }

    #[test]
    fn hybrid_startup_uses_small_gpu_memory_blocks() {
        let Ok(renderer) = futures::executor::block_on(VelloHybridRenderer::new_headless()) else {
            eprintln!("GPU allocation regression not exercised: no Hybrid adapter");
            return;
        };
        let Some(report) = renderer.device.generate_allocator_report() else {
            eprintln!("GPU allocation regression not exercised: no allocator report");
            return;
        };
        // A fresh renderer only needs its initial buffers and tiny textures.
        // Allow room for backend-specific alignment and memory types.
        assert!(
            report.total_reserved_bytes <= 32 * 1024 * 1024,
            "initial renderer resources reserve excessive GPU memory: {report:?}"
        );
    }

    #[test]
    fn hybrid_concurrent_headless_construction_keeps_independent_readbacks() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};

        const WORKERS: usize = 2;
        const ROUNDS: usize = 2;
        // Independent instances may initialize together, but native loader
        // initialization must finish before another caller enters it. Keep
        // both renderers alive past construction, then read them back in
        // parallel, so the gate cannot accidentally cover their lifetimes.
        let barrier = Arc::new(std::sync::Barrier::new(WORKERS));
        let workers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut results = Vec::new();
                    for round in 0..ROUNDS {
                        barrier.wait();
                        let renderer = catch_unwind(|| {
                            futures::executor::block_on(VelloHybridRenderer::new_headless())
                        });
                        // Reach this barrier even after an unavailable
                        // adapter or panic, so another worker cannot wait
                        // forever merely because this attempt failed.
                        barrier.wait();
                        let renderer = match renderer {
                            Ok(Ok(renderer)) => renderer,
                            Ok(Err(error)) => {
                                eprintln!("Concurrent Hybrid construction unavailable: {error}");
                                results.push(Ok(false));
                                continue;
                            }
                            Err(payload) => {
                                results.push(Err(panic_message(payload)));
                                continue;
                            }
                        };
                        // Scene creation, rendering, and renderer destruction
                        // must all finish before this worker's next barrier,
                        // including when one of those operations panics.
                        let result = catch_unwind(AssertUnwindSafe(move || {
                        let mut renderer = renderer;
                        let color = [[255, 0, 0, 255], [0, 0, 255, 255]][(worker + round) % 2];
                        let handle = ImageHandle(1);
                        let scene = Scene {
                            viewport: ViewportMetrics::from_physical(
                                PhysicalSize::new(8, 8),
                                ScaleFactor::default(),
                            ),
                            primitives: vec![DisplayCommand::Image {
                                rect: CssRect::new(0., 0., 8., 8.),
                                handle,
                                source_rect: None,
                                fit: ImageFit::Fill,
                                sampling: ImageSampling::Nearest,
                                clip: None,
                                node: 0,
                                link: None,
                            }],
                            controls: Vec::new(),
                            content_viewport: CssRect::new(0., 0., 8., 8.),
                            image_store: Default::default(),
                            canvas_images: Default::default(),
                            page_scroll_containers: Vec::new(),
                            page_size: CssSize::new(8., 8.),
                        };
                        scene.image_store.insert(
                            handle,
                            ImageResource {
                                svg_source: None,
                                width: 1,
                                height: 1,
                                rgba: Arc::from(color),
                                has_alpha: false,
                            },
                        );
                        renderer.render_rgba(&scene).and_then(|frame| {
                            if frame.size == PhysicalSize::new(8, 8)
                                && frame.pixels.len() == 8 * 8 * 4
                                && frame.pixels.as_chunks::<4>().0.iter().all(|p| *p == color)
                            {
                                Ok(true)
                            } else {
                                Err(format!(
                                    "worker {worker}, round {round}: independent readback lost its {color:?} pixels"
                                ))
                            }
                        })
                        }))
                        .unwrap_or_else(|payload| Err(panic_message(payload)));
                        results.push(result);
                    }
                    results
                })
            })
            .collect();
        // Join every worker before reporting any stored failure, so a failed
        // round cannot leave another test's GPU work running in the background.
        let rounds: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
        let mut completed = 0;
        for worker in rounds {
            for result in worker.unwrap() {
                completed += usize::from(result.expect("concurrent Hybrid readback failed"));
            }
        }
        if completed == 0 {
            eprintln!("Concurrent Hybrid readback not exercised: no Hybrid adapter");
            return;
        }
        assert_eq!(completed, WORKERS * ROUNDS);
    }

    #[test]
    fn svg_cache_variants_obey_budget_and_frame_lifetime_hybrid() {
        let Ok(mut renderer) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("SVG cache budget regression not exercised: no Hybrid adapter");
            return;
        };
        super::super::image_raster_tests::check_svg_cache_budget(|scene| {
            let frame = renderer.render_rgba(scene).unwrap();
            (frame, renderer.images.len())
        });
    }

    #[test]
    fn hybrid_bitmap_glyphs_render_without_fallback_or_atlas_growth() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};
        let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("Bitmap-glyph GPU regression not exercised: no Hybrid adapter");
            return;
        };
        let mut scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(180, 180),
                ScaleFactor::default(),
            ),
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0.0, 0.0, 180.0, 180.0),
            image_store: Default::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(180.0, 180.0),
        };
        // Include sizes beyond the experimental glyph cache's limit. These
        // must still render via ordinary image uploads, not panic to CPU.
        for size in [48.0, 128.0, 320.0] {
            let shaped = crate::text::shape(
                "👍",
                &crate::text::TextStyle {
                    family: "Noto Color Emoji".into(),
                    size,
                    ..Default::default()
                },
            );
            scene.primitives = vec![DisplayCommand::GlyphRun {
                origin: CssPoint::new(4.0, 4.0),
                shaped,
                color: PaintColor::Rgba(0, 0, 0, 255),
                decoration: crate::render::TextDecorationPaint {
                    color: PaintColor::Rgba(0, 0, 0, 255),
                    style: crate::render::DecorationStyle::Solid,
                    thickness: None,
                    underline_offset: None,
                },
                shadows: Vec::new(),
                clip: None,
                node: 0,
                link: None,
                selection: Default::default(),
            }];
            for _ in 0..20 {
                let frame = hybrid
                    .render_rgba(&scene)
                    .expect("bitmap glyph stays on Hybrid");
                let colored = frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|p| {
                        p[3] > 0 && p[..3].iter().max().unwrap() - p[..3].iter().min().unwrap() > 50
                    })
                    .count();
                assert!(colored > 100, "missing color bitmap at {size}px: {colored}");
                assert_eq!(
                    hybrid.resources.image_atlas_count(),
                    1,
                    "temporary glyph images must release their atlas allocations"
                );
            }
        }
    }

    #[test]
    fn hybrid_atlas_growth_preserves_upload_order_and_row_padding() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};
        use crate::render::ImageStore;

        let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("Atlas-growth pixel regression not exercised: no Hybrid adapter");
            return;
        };
        // Both already-aligned and padded CPU rows. A deliberately small
        // atlas forces growth without allocating a production-sized page.
        for width in [64, 65] {
            let mut settings = vello_gpu::RenderSettings::default();
            settings.memory_settings.image_atlas_config.atlas_size = (96, 128);
            (hybrid.renderer, hybrid.resources) = vello_gpu::Renderer::new_with(
                &hybrid.device,
                &RenderTargetConfig {
                    format: hybrid.format,
                    width: 64,
                    height: 32,
                },
                settings,
            );
            hybrid.images.clear();
            let store = ImageStore::default();
            let image = |rgba: [u8; 4]| ImageResource {
                svg_source: None,
                width,
                height: 96,
                rgba: Arc::from(rgba.repeat(width as usize * 96)),
                has_alpha: false,
            };
            let first = ImageHandle::for_source("test:atlas-first");
            let second = ImageHandle::for_source("test:atlas-second");
            let command = |handle, x| DisplayCommand::Image {
                rect: CssRect::new(x, 0.0, 32.0, 32.0),
                handle,
                source_rect: None,
                fit: ImageFit::Fill,
                sampling: ImageSampling::Nearest,
                clip: None,
                node: 0,
                link: None,
            };
            let mut scene = Scene {
                viewport: ViewportMetrics::from_physical(
                    PhysicalSize::new(64, 32),
                    ScaleFactor::default(),
                ),
                primitives: vec![command(first, 0.0)],
                controls: Vec::new(),
                content_viewport: CssRect::new(0.0, 0.0, 64.0, 32.0),
                image_store: store.clone(),
                canvas_images: Default::default(),
                page_scroll_containers: Vec::new(),
                page_size: CssSize::new(64.0, 32.0),
            };
            store.insert(first, image([255, 0, 0, 255]));
            hybrid.render_rgba(&scene).unwrap();
            store.insert(second, image([0, 255, 0, 255]));
            store.insert(first, image([0, 0, 255, 255]));
            // New allocation grows/copies the atlas before an update to an
            // existing allocation. The copy must not overwrite that update.
            scene.primitives = vec![command(second, 32.0), command(first, 0.0)];
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert!(hybrid.resources.image_atlas_count() >= 2);
            for y in [1, 16, 30] {
                assert_eq!(
                    &frame.pixels[(y * 64 + 16) * 4..][..4],
                    &[0, 0, 255, 255],
                    "old allocation updated after growth, row width {width}, y={y}"
                );
                assert_eq!(
                    &frame.pixels[(y * 64 + 48) * 4..][..4],
                    &[0, 255, 0, 255],
                    "new allocation after growth, row width {width}, y={y}"
                );
            }
        }
    }

    #[test]
    fn hybrid_adaptive_atlas_grows_around_a_retained_image_and_reclaims_space() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};
        use vello_common::multi_atlas::AtlasId;

        let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("Adaptive atlas pixel regression not exercised: no Hybrid adapter");
            return;
        };
        let small = ImageHandle::for_source("test:adaptive-atlas-small");
        let large = ImageHandle::for_source("test:adaptive-atlas-large");
        let command = |handle, x| DisplayCommand::Image {
            rect: CssRect::new(x, 0.0, 32.0, 32.0),
            handle,
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Smooth,
            clip: None,
            node: 0,
            link: None,
        };
        let image = |width, height, rgba: [u8; 4]| ImageResource {
            svg_source: None,
            width,
            height,
            rgba: Arc::from(rgba.repeat((width * height) as usize)),
            has_alpha: false,
        };
        let pixel = |frame: &OwnedRgbaFrame, x: usize, y: usize| -> [u8; 4] {
            let start = (y * 64 + x) * 4;
            frame.pixels[start..start + 4].try_into().unwrap()
        };
        let atlas_size = |hybrid: &VelloHybridRenderer| {
            let texture = hybrid.renderer.atlas_texture(AtlasId::new(0));
            (texture.width(), texture.height())
        };
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let blue = [0, 0, 255, 255];
        // A full-width, 129-row image occupies the start of the page, and
        // cannot fit after the 30-row image placed on the page behind it.
        // Removing it therefore moves the backing origin. Re-inserting it
        // forces the backing to grow towards a lower logical coordinate.
        for width in [64, 65] {
            let mut settings = vello_gpu::RenderSettings::default();
            settings.memory_settings.image_atlas_config.atlas_size = (width as u16, 192);
            (hybrid.renderer, hybrid.resources) =
                vello_gpu::Renderer::new_with_adaptive_image_atlases(
                    &hybrid.device,
                    &RenderTargetConfig {
                        format: hybrid.format,
                        width: 64,
                        height: 32,
                    },
                    settings,
                );
            hybrid.images.clear();
            let mut scene = Scene {
                viewport: ViewportMetrics::from_physical(
                    PhysicalSize::new(64, 32),
                    ScaleFactor::default(),
                ),
                primitives: vec![command(small, 0.0)],
                controls: Vec::new(),
                content_viewport: CssRect::new(0.0, 0.0, 64.0, 32.0),
                image_store: Default::default(),
                canvas_images: Default::default(),
                page_scroll_containers: Vec::new(),
                page_size: CssSize::new(64.0, 32.0),
            };
            scene.image_store.insert(small, image(30, 30, red));
            hybrid.render_rgba(&scene).unwrap();
            assert_eq!(atlas_size(&hybrid), (64, 64));
            scene.image_store.insert(large, image(width, 129, green));
            scene.primitives = vec![command(large, 32.0)];
            hybrid.render_rgba(&scene).unwrap();
            scene.primitives.push(command(small, 0.0));
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(atlas_size(&hybrid), (width, 192));
            assert_eq!(pixel(&frame, 16, 16), red);
            assert_eq!(pixel(&frame, 48, 16), green);

            scene.primitives = vec![command(small, 0.0)];
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(atlas_size(&hybrid), (64, 64));
            assert_eq!(pixel(&frame, 16, 16), red);

            scene.image_store.insert(small, image(30, 30, blue));
            // An update to the old allocation must survive a resize both
            // before and after the new image triggers the copy.
            scene
                .primitives
                .insert(usize::from(width == 64), command(large, 32.0));
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(atlas_size(&hybrid), (width, 192));
            for y in [1, 16, 30] {
                assert_eq!(pixel(&frame, 16, y), blue);
                assert_eq!(pixel(&frame, 48, y), green);
            }

            // Abandon an encoder after it recorded a new image revision.
            // A subsequent frame must replay that upload even though the
            // scene still contains the very same image revision.
            scene.image_store.insert(small, image(30, 30, red));
            let mut abandoned = hybrid
                .begin_frame(scene.viewport.physical, "abandoned frame")
                .unwrap();
            hybrid.build_scene(&scene, &mut abandoned).unwrap();
            drop(abandoned);
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(pixel(&frame, 16, 16), red);
            assert_eq!(pixel(&frame, 48, 16), green);
        }
    }

    #[test]
    fn hybrid_reclaims_replaced_bitmap_after_invalid_pixels() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};

        let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("Bitmap replacement regression not exercised: no Hybrid adapter");
            return;
        };
        let mut settings = vello_gpu::RenderSettings::default();
        settings.memory_settings.image_atlas_config.atlas_size = (64, 64);
        settings.memory_settings.image_atlas_config.max_atlases = 1;
        (hybrid.renderer, hybrid.resources) = vello_gpu::Renderer::new_with_adaptive_image_atlases(
            &hybrid.device,
            &RenderTargetConfig {
                format: hybrid.format,
                width: 32,
                height: 16,
            },
            settings,
        );
        let handle = ImageHandle::for_source("test:bitmap-replacement");
        let command = |x| DisplayCommand::Image {
            rect: CssRect::new(x, 0., 16., 16.),
            handle,
            source_rect: None,
            fit: ImageFit::Fill,
            sampling: ImageSampling::Nearest,
            clip: None,
            node: 0,
            link: None,
        };
        let scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(32, 16),
                ScaleFactor::default(),
            ),
            primitives: vec![command(0.), command(16.)],
            controls: Vec::new(),
            content_viewport: CssRect::new(0., 0., 32., 16.),
            image_store: Default::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(32., 16.),
        };
        for (width, color) in [
            (64, Some([255, 0, 0, 255])),
            (48, Some([0, 0, 255, 255])),
            (64, None),
            (64, Some([0, 255, 0, 255])),
        ] {
            scene.image_store.insert(
                handle,
                ImageResource {
                    width,
                    height: 64,
                    rgba: Arc::from(
                        color.map_or_else(Vec::new, |rgba| rgba.repeat(width as usize * 64)),
                    ),
                    has_alpha: false,
                    svg_source: None,
                },
            );
            let frame = hybrid.render_rgba(&scene).unwrap();
            assert_eq!(hybrid.images.len(), usize::from(color.is_some()));
            if let Some(color) = color {
                for x in [8, 24] {
                    let pixel = (8 * 32 + x) * 4;
                    assert_eq!(&frame.pixels[pixel..pixel + 4], &color);
                }
            }
        }
    }

    #[test]
    fn svg_chart_stays_sharp_on_hybrid_after_resize() {
        use crate::core::{CssSize, ScaleFactor, ViewportMetrics};
        let Ok(mut hybrid) = futures::executor::block_on(VelloHybridRenderer::new_headless())
        else {
            eprintln!("SVG pixel regression not exercised: no Hybrid adapter");
            return;
        };
        let handle = ImageHandle::for_source("test:vector-chart");
        let source = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 600"><rect width="1200" height="600" fill="white"/><rect x="600" width="1" height="600" fill="black"/></svg>"#;
        let mut scene = Scene {
            viewport: ViewportMetrics::from_physical(
                PhysicalSize::new(1200, 600),
                ScaleFactor::default(),
            ),
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: CssRect::new(0., 0., 1200., 600.),
            image_store: Default::default(),
            canvas_images: Default::default(),
            page_scroll_containers: Vec::new(),
            page_size: CssSize::new(1200., 600.),
        };
        scene
            .image_store
            .insert(handle, crate::img::decode_graphical(source).unwrap());
        for (width, scale) in [(1200., 1.), (600., 2.), (1200., 2.), (1200., 1.)] {
            let physical = PhysicalSize::new((width * scale) as u32, (width * scale / 2.) as u32);
            scene.viewport = ViewportMetrics::from_physical(physical, ScaleFactor::new(scale));
            scene.primitives = vec![DisplayCommand::Image {
                rect: CssRect::new(0., 0., width as f32, width as f32 / 2.),
                handle,
                source_rect: None,
                fit: ImageFit::Fill,
                sampling: ImageSampling::Smooth,
                clip: None,
                node: 1,
                link: None,
            }];
            let frame = hybrid.render_rgba(&scene).unwrap();
            let offset = ((physical.height / 2 * physical.width + physical.width / 2) * 4) as usize;
            assert_eq!(
                &frame.pixels[offset..offset + 4],
                &[0, 0, 0, 255],
                "{width} at {scale}x"
            );
            assert_eq!(&frame.pixels[offset - 4..offset], &[255, 255, 255, 255]);
            let cached = hybrid
                .images
                .values()
                .find(|image| image.last_used_frame == hybrid.frame_id)
                .unwrap();
            assert_eq!((cached.width, cached.height), (300, 150));
            assert_eq!(
                (cached.upload_width, cached.upload_height),
                (physical.width, physical.height)
            );
        }
    }

    #[test]
    fn surface_format_prefers_non_srgb_reference_channels() {
        assert_eq!(
            preferred_surface_format(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Bgra8Unorm,]),
            Some(TextureFormat::Bgra8Unorm)
        );
    }

    #[test]
    fn oversized_images_fit_the_hybrid_atlas_without_changing_aspect_ratio() {
        assert_eq!(
            bounded_image_dimensions(3840, 5160, HYBRID_IMAGE_ATLAS_LIMIT),
            Some((3048, 4096))
        );
        assert_eq!(
            bounded_image_dimensions(8192, 1024, HYBRID_IMAGE_ATLAS_LIMIT),
            Some((4096, 512))
        );
        assert_eq!(
            bounded_image_dimensions(320, 240, HYBRID_IMAGE_ATLAS_LIMIT),
            Some((320, 240))
        );
    }

    #[test]
    fn hybrid_upload_resamples_pixels_but_retains_separate_natural_size() {
        let image = ImageResource {
            svg_source: None,
            width: 4,
            height: 2,
            rgba: Arc::from(vec![255; 4 * 2 * 4]),
            has_alpha: false,
        };
        let (width, height, pixels) = hybrid_image_pixels(&image, 2).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels.len(), 2 * 4, "two premultiplied RGBA8 pixels");
        assert_eq!((image.width, image.height), (4, 2));
    }
}
