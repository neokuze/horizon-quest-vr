//! Android OpenXR presentation. Handles crossing from wgpu into Vulkan and
//! OpenXR so the game renderer can stay safe Rust.

use ash::vk::{self, Handle as _};
use openxr as xr;
use wgpu::hal::{self, api::Vulkan};
use winit::platform::android::activity::AndroidApp;
pub use xr::{Extent2Di, Offset2Di, Rect2Di, View};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const STEREO: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;
const OPAQUE: xr::EnvironmentBlendMode = xr::EnvironmentBlendMode::OPAQUE;

struct Runtime {
    /// The Touch controllers' actions; absent when the runtime refused them (no input in VR).
    controls: Option<Controls>,
    instance: xr::Instance,
    system: xr::SystemId,
    views: [xr::ViewConfigurationView; 2],
    _activity: AndroidApp,
}

pub struct Gpu {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub presenter: Presenter,
}

pub fn open(
    activity: AndroidApp,
    describe: impl FnOnce(&wgpu::Adapter) -> Result<wgpu::DeviceDescriptor<'static>>,
) -> Result<Gpu> {
    let runtime = Runtime::load(activity)?;
    let (instance, adapter) = runtime.open_adapter()?;
    let desc = describe(&adapter)?;
    let (device, queue) = runtime.open_device(&adapter, &desc)?;
    let presenter = runtime.bind(&device)?;
    Ok(Gpu {
        instance,
        adapter,
        device,
        queue,
        presenter,
    })
}

impl Runtime {
    fn load(activity: AndroidApp) -> Result<Self> {
        // AndroidApp owns the JNI reference to the Activity for this instance's lifetime.
        let android = unsafe {
            xr::AndroidPlatformInfo::new(activity.vm_as_ptr(), activity.activity_as_ptr())
        };
        let entry = unsafe { xr::Entry::load(&android) }?;
        let offered = entry.enumerate_extensions()?;
        if !offered.khr_android_create_instance || !offered.khr_vulkan_enable2 {
            return Err("runtime lacks Android/Vulkan OpenXR extensions".into());
        }
        let mut enabled = xr::ExtensionSet::default();
        enabled.khr_android_create_instance = true;
        enabled.khr_vulkan_enable2 = true;
        let instance = entry.create_instance(
            &xr::ApplicationInfo {
                application_name: "Horizon",
                engine_name: "Horizon",
                api_version: xr::Version::new(1, 0, 0),
                ..Default::default()
            },
            &enabled,
            &[],
            &android,
        )?;
        let system = instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
        log::info!("Horizon OpenXR: runtime {:?}", instance.properties()?);
        let views: [xr::ViewConfigurationView; 2] = instance
            .enumerate_view_configuration_views(system, STEREO)?
            .try_into()
            .map_err(|_| "OpenXR runtime did not offer two stereo views")?;
        if !instance
            .enumerate_environment_blend_modes(system, STEREO)?
            .contains(&OPAQUE)
        {
            return Err("runtime lacks opaque stereo composition".into());
        }

        let controls = Controls::new(&instance)
            .inspect_err(|error| log::warn!("Horizon OpenXR: no controller input: {error}"))
            .ok();
        Ok(Self {
            controls,
            instance,
            system,
            views,
            _activity: activity,
        })
    }

    fn open_adapter(&self) -> Result<(wgpu::Instance, wgpu::Adapter)> {
        let requirements = self
            .instance
            .graphics_requirements::<xr::Vulkan>(self.system)?;
        let entry = unsafe { ash::Entry::load() }?;
        let supported =
            unsafe { entry.try_enumerate_instance_version() }?.unwrap_or(vk::API_VERSION_1_0);
        let version = [
            vk::API_VERSION_1_3,
            vk::API_VERSION_1_2,
            vk::API_VERSION_1_1,
        ]
        .into_iter()
        .find(|&v| {
            let api = xr::Version::new(
                vk::api_version_major(v) as u16,
                vk::api_version_minor(v) as u16,
                0,
            );
            v <= supported
                && api >= requirements.min_api_version_supported
                && (api.major(), api.minor())
                    <= (
                        requirements.max_api_version_supported.major(),
                        requirements.max_api_version_supported.minor(),
                    )
        })
        .ok_or("no compatible OpenXR Vulkan version (need Vulkan 1.1 or newer)")?;
        let flags = wgpu::InstanceFlags::ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER;
        let extensions = hal::vulkan::Instance::desired_extensions(&entry, version, flags)?;
        let names: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
        let app = vk::ApplicationInfo::default()
            .application_name(c"Horizon")
            .api_version(version);
        let info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_extension_names(&names);
        // The pointers are Vulkan ABI types on both sides of the OpenXR wrapper.
        let get_proc = unsafe { std::mem::transmute(entry.static_fn().get_instance_proc_addr) };
        let raw = unsafe {
            self.instance
                .create_vulkan_instance(self.system, get_proc, (&raw const info).cast())
        }?
        .map_err(vk::Result::from_raw)?;
        let raw =
            unsafe { ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(raw as u64)) };
        let instance_handle = raw.handle().as_raw();
        let sdk = android_system_properties::AndroidSystemProperties::new()
            .get("ro.build.version.sdk")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        // HAL takes ownership of the instance created with the extension set it requires.
        let hal_instance = unsafe {
            hal::vulkan::Instance::from_raw(
                entry,
                raw,
                version,
                sdk,
                None,
                extensions,
                flags,
                Default::default(),
                false,
                None,
            )
        }?;
        let physical = unsafe {
            self.instance
                .vulkan_graphics_device(self.system, instance_handle as _)
        }?;
        let physical = vk::PhysicalDevice::from_raw(physical as u64);
        let exposed = hal_instance
            .expose_adapter(physical)
            .ok_or("wgpu cannot use the OpenXR Vulkan device")?;
        let instance = unsafe { wgpu::Instance::from_hal::<Vulkan>(hal_instance) };
        let adapter = unsafe { instance.create_adapter_from_hal::<Vulkan>(exposed) };
        Ok((instance, adapter))
    }

    fn open_device(
        &self,
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> Result<(wgpu::Device, wgpu::Queue)> {
        let opened = {
            let hal = unsafe { adapter.as_hal::<Vulkan>() }.ok_or("missing Vulkan adapter")?;
            let raw_instance = hal.shared_instance().raw_instance();
            let queue_family = unsafe {
                raw_instance.get_physical_device_queue_family_properties(hal.raw_physical_device())
            }
            .iter()
            .position(|family| {
                family.queue_count > 0
                    && family
                        .queue_flags
                        .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .ok_or("no graphics/compute queue on the OpenXR Vulkan device")?
                as u32;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(queue_family)
                .queue_priorities(&[1.0])];
            let features = desc.required_features;
            let extensions = hal.required_device_extensions(features);
            let mut physical_features = hal.physical_device_features(&extensions, features);
            let names: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
            let info = physical_features.add_to_device_create(
                vk::DeviceCreateInfo::default()
                    .queue_create_infos(&queues)
                    .enabled_extension_names(&names),
            );
            let get_proc = unsafe {
                std::mem::transmute(
                    hal.shared_instance()
                        .entry()
                        .static_fn()
                        .get_instance_proc_addr,
                )
            };
            let raw = unsafe {
                self.instance.create_vulkan_device(
                    self.system,
                    get_proc,
                    hal.raw_physical_device().as_raw() as _,
                    (&raw const info).cast(),
                )
            }?
            .map_err(vk::Result::from_raw)?;
            let raw = unsafe {
                ash::Device::load(raw_instance.fp_v1_0(), vk::Device::from_raw(raw as u64))
            };
            // Use the same queue and feature chain for wgpu as for xrCreateVulkanDeviceKHR.
            unsafe {
                hal.device_from_raw(
                    raw,
                    None,
                    &extensions,
                    features,
                    &desc.required_limits,
                    &desc.memory_hints,
                    queue_family,
                    0,
                )
            }?
        };
        let (device, queue) = unsafe { adapter.create_device_from_hal::<Vulkan>(opened, desc) }?;
        Ok((device, queue))
    }

    fn bind(self, device: &wgpu::Device) -> Result<Presenter> {
        let mut presenter = Presenter {
            active: None,
            pad: Controllers::default(),
            pointer: None,
            runtime: self,
            device: device.clone(),
            failed: false,
        };
        presenter.resume()?;
        Ok(presenter)
    }
}

pub struct Presenter {
    // The swapchains and session must die before their Vulkan device.
    active: Option<Session>,
    /// The controllers as of the last frame.
    pad: Controllers,
    /// Where the laser meets the menu panel, as of the last frame.
    pointer: Option<Pointer>,
    runtime: Runtime,
    device: wgpu::Device,
    failed: bool,
}

impl Presenter {
    pub fn has_session(&self) -> bool {
        self.active.is_some()
    }

    pub fn resume(&mut self) -> Result<()> {
        if self.failed || self.active.is_some() {
            return Ok(());
        }
        let mut session = Session::new(
            &self.runtime.instance,
            self.runtime.system,
            self.runtime.views,
            &self.device,
        )?;
        if let Some(controls) = &self.runtime.controls {
            let attached = session
                .session
                .attach_action_sets(&[&controls.set])
                .map_err(Into::into)
                .and_then(|()| -> Result<[xr::Space; 2]> {
                    let space = |action: &xr::Action<xr::Posef>| {
                        action.create_space(&session.session, xr::Path::NULL, xr::Posef::IDENTITY)
                    };
                    Ok([space(&controls.aims[0])?, space(&controls.aims[1])?])
                });
            match attached {
                Ok(aims) => session.aims = Some(aims),
                Err(error) => log::warn!("Horizon OpenXR: controllers not attached: {error}"),
            }
        }
        self.active = Some(session);
        Ok(())
    }

    pub fn suspend(&mut self) {
        // A new NativeWindow gets a fresh session. This also handles a pause
        // during which winit delivers no further redraws to poll STOPPING.
        self.active = None;
        self.pad = Controllers::default();
        self.pointer = None;
    }

    /// Where the laser points on the menu panel (0..1 across and down), and whether its
    /// trigger is pulled; nothing when it points elsewhere or no panel is up.
    pub fn pointer(&self) -> Option<Pointer> {
        self.pointer
    }

    /// Where each controller points (left, right), relative to the head's centre (as the
    /// eyes are drawn), as of the last frame.
    pub fn aims(&self) -> [Option<xr::Posef>; 2] {
        self.active.as_ref().map_or([None; 2], |session| {
            let centre = session.head_centre.unwrap_or([0.0; 3]);
            session.aim_local.map(|aim| {
                aim.map(|mut pose| {
                    pose.position.x -= centre[0];
                    pose.position.y -= centre[1];
                    pose.position.z -= centre[2];
                    pose
                })
            })
        })
    }

    /// Where the head's centre stood in the room (the eyes' space) at the last frame.
    pub fn head_centre(&self) -> Option<[f32; 3]> {
        self.active.as_ref().and_then(|session| session.head_centre)
    }

    /// The size OpenXR recommends for each eye's picture, once a session is up.
    pub fn eye_size(&self) -> Option<[u32; 2]> {
        self.active.as_ref().map(|session| session.eyes[0].size())
    }

    /// The Touch controllers as of the last frame (nothing while the game is not focused).
    pub fn controllers(&self) -> Controllers {
        self.pad
    }

    /// Vibrate controller `hand` (0 left, 1 right) at `amplitude` (0 to 1) for `seconds`.
    pub fn vibrate(&self, hand: usize, amplitude: f32, seconds: f32) {
        let (Some(session), Some(controls)) = (&self.active, &self.runtime.controls) else {
            return;
        };
        if !session.focused || hand > 1 {
            return;
        }
        let pulse = xr::HapticVibration::new()
            .amplitude(amplitude.clamp(0.0, 1.0))
            .frequency(xr::FREQUENCY_UNSPECIFIED)
            .duration(xr::Duration::from_nanos((seconds.max(0.0) * 1.0e9) as i64));
        if let Err(error) =
            controls.haptics[hand].apply_feedback(&session.session, xr::Path::NULL, &pulse)
        {
            log::warn!("Horizon OpenXR: vibration: {error}");
        }
    }

    pub fn fallback(&mut self, error: &dyn std::error::Error) {
        log::warn!("Horizon OpenXR: {error}; returning to flat mode");
        self.failed = true;
        self.suspend();
    }

    /// Draw one stereo frame (or one head-locked menu). The callback must finish
    /// submitting its work before handing the texture to the compositor.
    pub fn render(
        &mut self,
        queue: &wgpu::Queue,
        menu: bool,
        aspect: f32,
        ui: Ui,
        mut draw: impl FnMut(Option<xr::View>, [u32; 2]) -> Result<Option<wgpu::Texture>>,
        mut hud: impl FnMut() -> Result<Option<wgpu::Texture>>,
    ) -> Result<Option<bool>> {
        let Some(session) = &mut self.active else {
            return Ok(None);
        };
        session.poll(&self.runtime.instance)?;
        self.pad = match &self.runtime.controls {
            Some(controls) if session.focused => {
                controls.read(&session.session).unwrap_or_else(|error| {
                    log::warn!("Horizon OpenXR: controllers: {error}");
                    Controllers::default()
                })
            }
            _ => Controllers::default(),
        };
        let hand = if self.pad.triggers[0] > self.pad.triggers[1] + 0.3 {
            0
        } else {
            1
        };
        let pulled = [self.pad.triggers[0] > 0.5, self.pad.triggers[1] > 0.5];
        if session.running {
            let drawn = session.render(queue, menu, aspect, ui, hand, &mut draw, &mut hud);
            let hand = session.pointer_hand;
            self.pointer = session.pointer.map(|at| Pointer {
                at,
                click: pulled[hand],
                right: self.pad.grips[hand],
                shift: pulled[1 - hand],
            });
            drawn.map(Some)
        } else {
            self.pointer = None;
            Ok(None)
        }
    }
}

struct Session {
    eyes: [Eye; 2],
    /// The HUD and menus, drawn once and shown on a panel in front of the head.
    hud: Option<Eye>,
    /// The controllers' aim poses, once the controls are attached.
    aims: Option<[xr::Space; 2]>,
    /// A small swapchain of one colour: the laser beam and its dot.
    beam: Option<Eye>,
    /// The comfort vignette: black at the edges of the view, clear in the middle (filled once).
    vignette: Option<Eye>,
    /// Where the laser meets the panel this frame, and which hand points.
    pointer: Option<[f32; 2]>,
    pointer_hand: usize,
    /// The controllers' aim poses this frame, in the space the eyes are located in.
    aim_local: [Option<xr::Posef>; 2],
    /// Where the head's centre (between the eyes) stood this frame, in that space.
    head_centre: Option<[f32; 3]>,
    /// Where an open menu's panel stands in the room (Vivecraft-like: placed in front of the
    /// head when it opens, then still), until it closes.
    anchor: Option<xr::Posef>,
    vk_format: vk::Format,
    format: wgpu::TextureFormat,
    local: xr::Space,
    head: xr::Space,
    waiter: xr::FrameWaiter,
    stream: xr::FrameStream<xr::Vulkan>,
    session: xr::Session<xr::Vulkan>,
    blitter: wgpu::util::TextureBlitter,
    device: wgpu::Device,
    running: bool,
    /// FOCUSED: the runtime gives this app the controllers.
    focused: bool,
    submitted: bool,
    submitted_stereo: bool,
    tracking_lost: bool,
}

impl Session {
    fn new(
        instance: &xr::Instance,
        system: xr::SystemId,
        views: [xr::ViewConfigurationView; 2],
        device: &wgpu::Device,
    ) -> Result<Self> {
        let (session, waiter, stream) = {
            let vk =
                unsafe { device.as_hal::<Vulkan>() }.ok_or("OpenXR requires a Vulkan device")?;
            // The device (and its instance) stay alive until this session is destroyed.
            unsafe {
                instance.create_session::<xr::Vulkan>(
                    system,
                    &xr::vulkan::SessionCreateInfo {
                        instance: vk.shared_instance().raw_instance().handle().as_raw() as _,
                        physical_device: vk.raw_physical_device().as_raw() as _,
                        device: vk.raw_device().handle().as_raw() as _,
                        queue_family_index: vk.queue_family_index(),
                        queue_index: vk.queue_index(),
                    },
                )
            }?
        };
        let local =
            session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;
        let head =
            session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;
        let formats = session.enumerate_swapchain_formats()?;
        let (vk_format, format) = [
            (
                vk::Format::R8G8B8A8_SRGB,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            ),
            (
                vk::Format::B8G8R8A8_SRGB,
                wgpu::TextureFormat::Bgra8UnormSrgb,
            ),
        ]
        .into_iter()
        .find(|(vk, _)| formats.contains(&(vk.as_raw() as _)))
        .ok_or("runtime offers no sRGB OpenXR swapchain format")?;
        let [left, right] = views;
        let eyes = [
            Eye::for_view(&session, device, left, vk_format, format)?,
            Eye::for_view(&session, device, right, vk_format, format)?,
        ];
        log::info!(
            "Horizon OpenXR: session created, {:?}, eyes {}x{} and {}x{}",
            format,
            eyes[0].rect.extent.width,
            eyes[0].rect.extent.height,
            eyes[1].rect.extent.width,
            eyes[1].rect.extent.height,
        );
        let blitter = wgpu::util::TextureBlitterBuilder::new(device, format)
            .sample_type(wgpu::FilterMode::Linear)
            .build();
        Ok(Self {
            eyes,
            hud: None,
            aims: None,
            beam: None,
            vignette: None,
            pointer: None,
            pointer_hand: 1,
            aim_local: [None; 2],
            head_centre: None,
            anchor: None,
            vk_format,
            format,
            local,
            head,
            waiter,
            stream,
            session,
            blitter,
            device: device.clone(),
            running: false,
            focused: false,
            submitted: false,
            submitted_stereo: false,
            tracking_lost: false,
        })
    }

    fn poll(&mut self, instance: &xr::Instance) -> Result<()> {
        let mut buffer = xr::EventDataBuffer::new();
        while let Some(event) = instance.poll_event(&mut buffer)? {
            match event {
                xr::Event::SessionStateChanged(change)
                    if change.session() == self.session.as_raw() =>
                {
                    let state = change.state();
                    log::info!("Horizon OpenXR: session {state:?}");
                    self.focused = state == xr::SessionState::FOCUSED;
                    match state {
                        xr::SessionState::READY => {
                            self.session.begin(STEREO)?;
                            self.running = true;
                        }
                        xr::SessionState::STOPPING => {
                            self.running = false;
                            self.session.end()?;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                            return Err(format!("session {state:?}").into());
                        }
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => {
                    return Err("OpenXR instance loss pending".into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn render(
        &mut self,
        queue: &wgpu::Queue,
        menu: bool,
        aspect: f32,
        ui: Ui,
        hand: usize,
        draw: &mut impl FnMut(Option<xr::View>, [u32; 2]) -> Result<Option<wgpu::Texture>>,
        hud: &mut impl FnMut() -> Result<Option<wgpu::Texture>>,
    ) -> Result<bool> {
        let state = self.waiter.wait()?;
        self.stream.begin()?;
        let time = state.predicted_display_time;
        let valid =
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID;
        self.aim_local = match &self.aims {
            Some(aims) => std::array::from_fn(|i| {
                aims[i]
                    .locate(&self.local, time)
                    .ok()
                    .filter(|l| l.location_flags.contains(valid))
                    .map(|l| l.pose)
            }),
            None => [None; 2],
        };
        let head = self
            .head
            .locate(&self.local, time)
            .ok()
            .filter(|l| l.location_flags.contains(valid))
            .map(|l| l.pose);
        if ui.vignette && self.vignette.is_none() {
            self.vignette = self.make_vignette(queue);
        }
        // A menu's panel stays where it opened; the play HUD goes to the wrist.
        if menu || ui.menu {
            if self.anchor.is_none() {
                self.anchor = head.map(anchor_in_front);
            }
        } else {
            self.anchor = None;
        }

        let rendered = if state.should_render {
            self.draw(queue, time, menu, draw, hud)
        } else {
            Ok(None)
        };
        // The laser: from the pointing controller to the menu's panel.
        let laser = match (self.anchor, head) {
            (Some(anchor), Some(head)) if rendered.as_ref().is_ok_and(Option::is_some) => {
                self.laser(queue, hand, anchor, v3(head.position), aspect)
            }
            _ => None,
        };
        self.pointer = laser.as_ref().and_then(|l| l.at);
        let beam = laser.as_ref().zip(self.beam.as_ref()).map(|(laser, beam)| {
            (
                xr::CompositionLayerQuad::new()
                    .space(&self.local)
                    .eye_visibility(xr::EyeVisibility::BOTH)
                    .pose(laser.beam)
                    .size(xr::Extent2Df {
                        width: BEAM_WIDTH,
                        height: laser.length,
                    })
                    .sub_image(beam.sub_image()),
                xr::CompositionLayerQuad::new()
                    .space(&self.local)
                    .eye_visibility(xr::EyeVisibility::BOTH)
                    .pose(laser.dot)
                    .size(xr::Extent2Df {
                        width: DOT_SIZE,
                        height: DOT_SIZE,
                    })
                    .sub_image(beam.sub_image()),
            )
        });
        let alpha = xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA;
        // Every successful xrBeginFrame gets exactly one xrEndFrame.
        let end = match &rendered {
            Ok(Some(Composition::Quad)) => {
                let layer = match self.anchor {
                    Some(anchor) => xr::CompositionLayerQuad::new()
                        .space(&self.local)
                        .pose(anchor),
                    None => xr::CompositionLayerQuad::new()
                        .space(&self.head)
                        .pose(panel_pose()),
                }
                .eye_visibility(xr::EyeVisibility::BOTH)
                .size(panel_size(aspect))
                .sub_image(self.eyes[0].sub_image());
                match &beam {
                    Some((line, dot)) => self.stream.end(time, OPAQUE, &[&layer, line, dot]),
                    None => self.stream.end(time, OPAQUE, &[&layer]),
                }
            }
            Ok(Some(Composition::Stereo(located, with_hud))) => {
                let views = std::array::from_fn::<_, 2, _>(|i| {
                    xr::CompositionLayerProjectionView::new()
                        .pose(located[i].pose)
                        .fov(located[i].fov)
                        .sub_image(self.eyes[i].sub_image())
                });
                let layer = xr::CompositionLayerProjection::new()
                    .space(&self.local)
                    .views(&views);
                let panel = self.hud.as_ref().filter(|_| *with_hud);
                // A menu: the whole HUD frame on its panel in the room.
                let menu_quad = panel.zip(self.anchor).map(|(panel, anchor)| {
                    xr::CompositionLayerQuad::new()
                        .space(&self.local)
                        .layer_flags(alpha)
                        .eye_visibility(xr::EyeVisibility::BOTH)
                        .pose(anchor)
                        .size(panel_size(aspect))
                        .sub_image(panel.sub_image())
                });
                // Play: the hotbar and bars on the left wrist (Vivecraft's wrist HUD) ...
                let wrist = panel
                    .filter(|_| self.anchor.is_none())
                    .zip(ui.hotbar)
                    .zip(self.aim_local[0])
                    .map(|((panel, rect), aim)| {
                        let (pose, size) = wrist_pose(aim, rect);
                        xr::CompositionLayerQuad::new()
                            .space(&self.local)
                            .layer_flags(alpha)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(pose)
                            .size(size)
                            .sub_image(panel.sub_image_rect(rect))
                    });
                // ... and, aiming with the head, only the crosshair ahead of it.
                let cross = panel
                    .filter(|_| self.anchor.is_none())
                    .zip(ui.crosshair)
                    .map(|(panel, (rect, width))| {
                        xr::CompositionLayerQuad::new()
                            .space(&self.head)
                            .layer_flags(alpha)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(panel_pose())
                            .size(xr::Extent2Df {
                                width,
                                height: width * rect.extent.height as f32
                                    / rect.extent.width as f32,
                            })
                            .sub_image(panel.sub_image_rect(rect))
                    });
                // ... the chat's lines on the same wrist, above the hotbar ...
                let chat = panel
                    .filter(|_| self.anchor.is_none())
                    .zip(ui.hotbar.zip(ui.chat))
                    .zip(self.aim_local[0])
                    .map(|((panel, (bar, rect)), aim)| {
                        let (pose, size) = wrist_chat_pose(aim, bar, rect);
                        xr::CompositionLayerQuad::new()
                            .space(&self.local)
                            .layer_flags(alpha)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(pose)
                            .size(size)
                            .sub_image(panel.sub_image_rect(rect))
                    });
                let vignette = self
                    .vignette
                    .as_ref()
                    .filter(|_| ui.vignette && self.anchor.is_none())
                    .map(|image| {
                        xr::CompositionLayerQuad::new()
                            .space(&self.head)
                            .layer_flags(alpha)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(xr::Posef {
                                position: xr::Vector3f {
                                    x: 0.0,
                                    y: 0.0,
                                    z: -VIGNETTE_DISTANCE,
                                },
                                ..xr::Posef::IDENTITY
                            })
                            .size(xr::Extent2Df {
                                width: VIGNETTE_DISTANCE * 4.0,
                                height: VIGNETTE_DISTANCE * 4.0,
                            })
                            .sub_image(image.sub_image())
                    });
                let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::Vulkan>> = vec![&layer];
                for quad in [&vignette, &menu_quad, &wrist, &cross, &chat]
                    .into_iter()
                    .flatten()
                {
                    layers.push(quad);
                }
                if let Some((line, dot)) = &beam {
                    layers.push(line);
                    layers.push(dot);
                }
                self.stream.end(time, OPAQUE, &layers)
            }
            _ => self.stream.end(time, OPAQUE, &[]),
        };
        let rendered = rendered?;
        end?;
        if rendered.is_some() && !self.submitted {
            self.submitted = true;
            log::info!("Horizon OpenXR: submitted first frame");
        }
        if matches!(rendered, Some(Composition::Stereo(..))) && !self.submitted_stereo {
            self.submitted_stereo = true;
            log::info!("Horizon OpenXR: submitted first stereo projection frame");
        }
        Ok(rendered.is_some())
    }

    fn draw(
        &mut self,
        queue: &wgpu::Queue,
        time: xr::Time,
        menu: bool,
        draw: &mut impl FnMut(Option<xr::View>, [u32; 2]) -> Result<Option<wgpu::Texture>>,
        hud: &mut impl FnMut() -> Result<Option<wgpu::Texture>>,
    ) -> Result<Option<Composition>> {
        let tracked = if menu {
            None
        } else {
            self.tracked_views(time)?
        };
        let Some(views) = tracked else {
            let eye = &mut self.eyes[0];
            let Some(texture) = draw(None, eye.size())? else {
                return Ok(None);
            };
            eye.blit(&self.device, queue, &texture, &self.blitter)?;
            return Ok(Some(Composition::Quad));
        };
        // The game's camera is the player's eye: each eye is drawn at its offset from the
        // head's centre, not where the head stands in the room (the layer keeps the poses).
        let centre = head_centre(&views);
        self.head_centre = Some(centre);
        let mut drawn = views;
        for view in &mut drawn {
            view.pose.position.x -= centre[0];
            view.pose.position.y -= centre[1];
            view.pose.position.z -= centre[2];
        }
        for (eye, view) in self.eyes.iter_mut().zip(drawn) {
            let Some(texture) = draw(Some(view), eye.size())? else {
                return Ok(None);
            };
            eye.blit(&self.device, queue, &texture, &self.blitter)?;
        }
        let with_hud = match hud()? {
            Some(texture) => {
                let size = [texture.width(), texture.height()];
                if self.hud.as_ref().is_none_or(|panel| panel.size() != size) {
                    self.hud = Some(Eye::new(
                        &self.session,
                        &self.device,
                        size,
                        self.vk_format,
                        self.format,
                    )?);
                }
                let panel = self.hud.as_mut().unwrap();
                panel.blit(&self.device, queue, &texture, &self.blitter)?;
                true
            }
            None => false,
        };
        Ok(Some(Composition::Stereo(views, with_hud)))
    }

    /// The comfort vignette's picture: clear within about 35 degrees of the view's centre,
    /// black from about 55 (at [`VIGNETTE_DISTANCE`], the quad spans 4 of it).
    fn make_vignette(&mut self, queue: &wgpu::Queue) -> Option<Eye> {
        const SIZE: u32 = 128;
        let mut eye = Eye::new(
            &self.session,
            &self.device,
            [SIZE, SIZE],
            self.vk_format,
            self.format,
        )
        .inspect_err(|error| log::warn!("Horizon OpenXR: no vignette: {error}"))
        .ok()?;
        let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let u = (x as f32 + 0.5) / SIZE as f32 * 2.0 - 1.0;
                let v = (y as f32 + 0.5) / SIZE as f32 * 2.0 - 1.0;
                let t = ((u.hypot(v) - 0.35) / 0.35).clamp(0.0, 1.0);
                let a = t * t * (3.0 - 2.0 * t);
                rgba[((y * SIZE + x) * 4 + 3) as usize] = (a * 255.0) as u8;
            }
        }
        eye.write(queue, &rgba)
            .inspect_err(|error| log::warn!("Horizon OpenXR: vignette: {error}"))
            .ok()?;
        Some(eye)
    }

    /// The pointing controller's ray in the room against the menu's panel at `anchor`;
    /// fills the beam's colour.
    fn laser(
        &mut self,
        queue: &wgpu::Queue,
        hand: usize,
        anchor: xr::Posef,
        head: [f32; 3],
        aspect: f32,
    ) -> Option<Laser> {
        let (hand, pose) = match self.aim_local[hand] {
            Some(pose) => (hand, pose),
            None => (1 - hand, self.aim_local[1 - hand]?),
        };
        self.pointer_hand = hand;
        if self.beam.is_none() {
            self.beam = Eye::new(
                &self.session,
                &self.device,
                [4, 4],
                self.vk_format,
                self.format,
            )
            .inspect_err(|error| log::warn!("Horizon OpenXR: no laser: {error}"))
            .ok();
        }
        self.beam
            .as_mut()?
            .fill(&self.device, queue, BEAM_COLOR)
            .ok()?;
        let origin = v3(pose.position);
        let dir = rotate(pose.orientation, [0.0, 0.0, -1.0]);
        // In the panel's own space it is the plane z = 0, facing +z.
        let inverse = conjugate(anchor.orientation);
        let local_origin = rotate(inverse, sub(origin, v3(anchor.position)));
        let local_dir = rotate(inverse, dir);
        let size = panel_size(aspect);
        let t = (local_dir[2] < -1e-4)
            .then(|| -local_origin[2] / local_dir[2])
            .filter(|t| *t > 0.0);
        let at = t.and_then(|t| {
            let h = add(local_origin, scale(local_dir, t));
            let u = h[0] / size.width + 0.5;
            let v = 0.5 - h[1] / size.height;
            ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some([u, v])
        });
        let end = match (at, t) {
            (Some(_), Some(t)) => add(origin, scale(dir, t)),
            _ => add(origin, scale(dir, LASER_REACH)),
        };
        let length = len(sub(end, origin)).max(1e-3);
        let mid = scale(add(origin, end), 0.5);
        // The beam: a thin quad along the ray, turned to face the eyes.
        let y = scale(sub(end, origin), 1.0 / length);
        let to_head = sub(head, mid);
        let z = sub(to_head, scale(y, dot(to_head, y)));
        let z = if len(z) < 1e-4 {
            [0.0, 0.0, 1.0]
        } else {
            scale(z, 1.0 / len(z))
        };
        let x = cross(y, z);
        let beam = xr::Posef {
            orientation: quat_from_axes(x, y, z),
            position: xr::Vector3f {
                x: mid[0],
                y: mid[1],
                z: mid[2],
            },
        };
        // The dot sits just in front of what the beam ends on, facing the head.
        let toward = sub(head, end);
        let toward = scale(toward, 0.01 / len(toward).max(1e-4));
        let dot_at = add(end, toward);
        let dot = xr::Posef {
            orientation: anchor.orientation,
            position: xr::Vector3f {
                x: dot_at[0],
                y: dot_at[1],
                z: dot_at[2],
            },
        };
        Some(Laser {
            at,
            beam,
            dot,
            length,
        })
    }

    fn tracked_views(&mut self, time: xr::Time) -> Result<Option<[xr::View; 2]>> {
        let (flags, views) = self.session.locate_views(STEREO, time, &self.local)?;
        let valid = flags
            .contains(xr::ViewStateFlags::ORIENTATION_VALID | xr::ViewStateFlags::POSITION_VALID);
        if !valid {
            if !std::mem::replace(&mut self.tracking_lost, true) {
                log::warn!(
                    "Horizon OpenXR: tracking unavailable ({flags:?}); showing the game on a panel"
                );
            }
            return Ok(None);
        }
        if std::mem::take(&mut self.tracking_lost) {
            log::info!("Horizon OpenXR: tracking restored");
        }
        let views = views
            .try_into()
            .map_err(|_| "runtime returned an incomplete stereo pose")?;
        Ok(Some(views))
    }
}

enum Composition {
    Quad,
    /// The eyes' views, and whether the HUD panel goes over them.
    Stereo([xr::View; 2], bool),
}

/// Where the menu and HUD panel floats: straight ahead of the head, far enough that the eyes
/// converge on it comfortably (QuestCraft-like), at eye level.
const PANEL_DISTANCE: f32 = 2.2;
/// The panel's width in metres: about 55 degrees of the view at that distance.
const PANEL_WIDTH: f32 = 2.3;

/// What the HUD shows outside menus, as rectangles of the HUD frame (x, y, width, height
/// in pixels): the hotbar and bars for the wrist, and the crosshair with its width in
/// metres at the panel's distance (only while the head aims).
#[derive(Clone, Copy, Debug, Default)]
pub struct Ui {
    /// A screen is open (pause, inventory, a container...): the panel stands in the room.
    pub menu: bool,
    pub hotbar: Option<xr::Rect2Di>,
    pub crosshair: Option<(xr::Rect2Di, f32)>,
    /// The chat's lines (lifted above the hotbar in VR), shown on the wrist above it.
    pub chat: Option<xr::Rect2Di>,
    /// The comfort vignette darkens the view's edges (while the stick moves or turns).
    pub vignette: bool,
}

/// A menu's panel when it opens: straight ahead of the head, level, at the usual distance,
/// facing it.
fn anchor_in_front(head: xr::Posef) -> xr::Posef {
    let f = rotate(head.orientation, [0.0, 0.0, -1.0]);
    let flat = [f[0], 0.0, f[2]];
    let flat = if len(flat) < 1e-3 {
        [0.0, 0.0, -1.0]
    } else {
        scale(flat, 1.0 / len(flat))
    };
    let p = add(v3(head.position), scale(flat, PANEL_DISTANCE));
    // Turned about y so its +z (its front) faces back along `flat`.
    let angle = (-flat[0]).atan2(-flat[2]);
    xr::Posef {
        orientation: xr::Quaternionf {
            x: 0.0,
            y: (angle * 0.5).sin(),
            z: 0.0,
            w: (angle * 0.5).cos(),
        },
        position: xr::Vector3f {
            x: p[0],
            y: p[1],
            z: p[2],
        },
    }
}

/// The wrist HUD on the left controller, as Vivecraft places it: beside the wrist, turned
/// to lie along the forearm, about 20 cm wide.
fn wrist_pose(aim: xr::Posef, rect: xr::Rect2Di) -> (xr::Posef, xr::Extent2Df) {
    let half = std::f32::consts::FRAC_PI_4;
    let turn_z = xr::Quaternionf {
        x: 0.0,
        y: 0.0,
        z: half.sin(),
        w: half.cos(),
    };
    let turn_y = xr::Quaternionf {
        x: 0.0,
        y: half.sin(),
        z: 0.0,
        w: half.cos(),
    };
    let orientation = quat_mul(quat_mul(aim.orientation, turn_z), turn_y);
    let offset = rotate(orientation, [-0.136, 0.12, 0.05]);
    let p = add(v3(aim.position), offset);
    let width = 0.2;
    (
        xr::Posef {
            orientation,
            position: xr::Vector3f {
                x: p[0],
                y: p[1],
                z: p[2],
            },
        },
        xr::Extent2Df {
            width,
            height: width * rect.extent.height as f32 / rect.extent.width as f32,
        },
    )
}

/// The band above the hotbar (the chat's lines, the action bar) on the wrist: a wider quad in
/// the hotbar's plane, its bottom edge just above the hotbar's top, centred on it.
fn wrist_chat_pose(
    aim: xr::Posef,
    bar: xr::Rect2Di,
    chat: xr::Rect2Di,
) -> (xr::Posef, xr::Extent2Df) {
    let (bar_pose, bar_size) = wrist_pose(aim, bar);
    // Its pixels three quarters the hotbar's size: the chat's 320 GUI pixels about 28 cm.
    let width = bar_size.width * 0.75 * chat.extent.width as f32 / bar.extent.width.max(1) as f32;
    let height = width * chat.extent.height as f32 / chat.extent.width.max(1) as f32;
    let up = bar_size.height * 0.5 + 0.005 + height * 0.5;
    let p = add(
        v3(bar_pose.position),
        rotate(bar_pose.orientation, [0.0, up, 0.0]),
    );
    (
        xr::Posef {
            orientation: bar_pose.orientation,
            position: xr::Vector3f {
                x: p[0],
                y: p[1],
                z: p[2],
            },
        },
        xr::Extent2Df { width, height },
    )
}

/// Halfway between the eyes.
fn head_centre(views: &[xr::View; 2]) -> [f32; 3] {
    let [a, b] = views.map(|v| v.pose.position);
    [(a.x + b.x) * 0.5, (a.y + b.y) * 0.5, (a.z + b.z) * 0.5]
}

fn panel_pose() -> xr::Posef {
    xr::Posef {
        position: xr::Vector3f {
            x: 0.0,
            // At eye level: the crosshair at its centre is where the head points.
            y: 0.0,
            z: -PANEL_DISTANCE,
        },
        ..xr::Posef::IDENTITY
    }
}

fn panel_size(aspect: f32) -> xr::Extent2Df {
    xr::Extent2Df {
        width: PANEL_WIDTH,
        height: PANEL_WIDTH / aspect,
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Ensure wgpu has finished referencing imported images before xrDestroySwapchain.
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

struct Eye {
    images: Vec<wgpu::Texture>,
    swapchain: xr::Swapchain<xr::Vulkan>,
    rect: xr::Rect2Di,
}

impl Eye {
    fn for_view(
        session: &xr::Session<xr::Vulkan>,
        device: &wgpu::Device,
        view: xr::ViewConfigurationView,
        vk_format: vk::Format,
        format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let size = [
            view.recommended_image_rect_width,
            view.recommended_image_rect_height,
        ];
        Self::new(session, device, size, vk_format, format)
    }

    fn new(
        session: &xr::Session<xr::Vulkan>,
        device: &wgpu::Device,
        [width, height]: [u32; 2],
        vk_format: vk::Format,
        format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let max = device.limits().max_texture_dimension_2d;
        let (width, height) = (width.min(max), height.min(max));
        let swapchain = session.create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | xr::SwapchainUsageFlags::TRANSFER_DST,
            format: vk_format.as_raw() as _,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        })?;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let label = Some("OpenXR color swapchain");
        let images = swapchain
            .enumerate_images()?
            .into_iter()
            .map(|image| {
                let raw = {
                    let vk = unsafe { device.as_hal::<Vulkan>() }
                        .ok_or("missing OpenXR Vulkan device")?;
                    // OpenXR owns these images. The no-op callback prevents HAL from freeing one.
                    unsafe {
                        vk.texture_from_raw(
                            vk::Image::from_raw(image),
                            &hal::TextureDescriptor {
                                label,
                                size,
                                mip_level_count: 1,
                                sample_count: 1,
                                dimension: wgpu::TextureDimension::D2,
                                format,
                                usage: wgpu::TextureUses::COLOR_TARGET
                                    | wgpu::TextureUses::COPY_DST,
                                memory_flags: hal::MemoryFlags::empty(),
                                view_formats: vec![],
                            },
                            Some(Box::new(|| {})),
                            hal::vulkan::TextureMemory::External,
                        )
                    }
                };
                Ok(unsafe {
                    device.create_texture_from_hal::<Vulkan>(
                        raw,
                        &wgpu::TextureDescriptor {
                            label,
                            size,
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format,
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                                | wgpu::TextureUsages::COPY_DST,
                            view_formats: &[],
                        },
                        wgpu::TextureUses::UNINITIALIZED,
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: width as i32,
                height: height as i32,
            },
        };
        Ok(Self {
            images,
            swapchain,
            rect,
        })
    }

    /// A part of the image (the wrist's hotbar, the crosshair).
    fn sub_image_rect(&self, rect: xr::Rect2Di) -> xr::SwapchainSubImage<'_, xr::Vulkan> {
        xr::SwapchainSubImage::new()
            .swapchain(&self.swapchain)
            .image_rect(rect)
    }

    fn sub_image(&self) -> xr::SwapchainSubImage<'_, xr::Vulkan> {
        xr::SwapchainSubImage::new()
            .swapchain(&self.swapchain)
            .image_rect(self.rect)
    }

    fn size(&self) -> [u32; 2] {
        [
            self.rect.extent.width as u32,
            self.rect.extent.height as u32,
        ]
    }

    /// Every pixel one colour (the laser's swapchain).
    fn fill(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        color: wgpu::Color,
    ) -> Result<()> {
        let index = self.swapchain.acquire_image()?;
        self.swapchain.wait_image(xr::Duration::INFINITE)?;
        let view = self.images[index as usize].create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("OpenXR laser"),
        });
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("OpenXR laser"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(color),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        }));
        queue.submit([encoder.finish()]);
        self.swapchain.release_image()?;
        Ok(())
    }

    /// Fill the image with `rgba` (four bytes a pixel, row by row), once: the compositor keeps
    /// showing the last released image.
    fn write(&mut self, queue: &wgpu::Queue, rgba: &[u8]) -> Result<()> {
        let index = self.swapchain.acquire_image()?;
        self.swapchain.wait_image(xr::Duration::INFINITE)?;
        let [width, height] = self.size();
        queue.write_texture(
            self.images[index as usize].as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([]);
        self.swapchain.release_image()?;
        Ok(())
    }

    fn blit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::Texture,
        blitter: &wgpu::util::TextureBlitter,
    ) -> Result<()> {
        let index = self.swapchain.acquire_image()?;
        self.swapchain.wait_image(xr::Duration::INFINITE)?;
        let source = target.create_view(&wgpu::TextureViewDescriptor {
            format: Some(target.format().add_srgb_suffix()),
            ..Default::default()
        });
        let destination = self.images[index as usize].create_view(&Default::default());
        let mut copy = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("OpenXR eye presentation"),
        });
        // Read the SDR picture as sRGB. Filtering happens in linear light and
        // the runtime receives sRGB again with COLOR_ATTACHMENT_OPTIMAL layout.
        blitter.copy(device, &mut copy, &source, &destination);
        queue.submit([copy.finish()]);
        // Calls into OpenXR may access this same queue. There are no pending
        // submit-thread jobs past wait(), and the render thread owns release.
        self.swapchain.release_image()?;
        Ok(())
    }
}

/// The Touch controllers, read once per frame: sticks in -1..1 (up is +y), the rest 0..1 or held.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Controllers {
    pub left_stick: [f32; 2],
    pub right_stick: [f32; 2],
    /// Left and right index triggers.
    pub triggers: [f32; 2],
    /// Left and right grips.
    pub grips: [bool; 2],
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    /// The left controller's menu button (☰).
    pub menu: bool,
    /// Left and right stick clicks.
    pub stick_clicks: [bool; 2],
}

struct Controls {
    set: xr::ActionSet,
    left_stick: xr::Action<xr::Vector2f>,
    right_stick: xr::Action<xr::Vector2f>,
    left_trigger: xr::Action<f32>,
    right_trigger: xr::Action<f32>,
    left_grip: xr::Action<bool>,
    right_grip: xr::Action<bool>,
    a: xr::Action<bool>,
    b: xr::Action<bool>,
    x: xr::Action<bool>,
    y: xr::Action<bool>,
    menu: xr::Action<bool>,
    left_click: xr::Action<bool>,
    right_click: xr::Action<bool>,
    /// Where each controller points (the laser).
    aims: [xr::Action<xr::Posef>; 2],
    /// Each controller's vibration (left, right).
    haptics: [xr::Action<xr::Haptic>; 2],
}

impl Controls {
    fn new(instance: &xr::Instance) -> Result<Self> {
        let set = instance.create_action_set("gameplay", "Gameplay", 0)?;
        let controls = Self {
            left_stick: set.create_action("move", "Move", &[])?,
            right_stick: set.create_action("look", "Look", &[])?,
            left_trigger: set.create_action("left_trigger", "Left trigger", &[])?,
            right_trigger: set.create_action("right_trigger", "Right trigger", &[])?,
            left_grip: set.create_action("left_grip", "Left grip", &[])?,
            right_grip: set.create_action("right_grip", "Right grip", &[])?,
            a: set.create_action("button_a", "A", &[])?,
            b: set.create_action("button_b", "B", &[])?,
            x: set.create_action("button_x", "X", &[])?,
            y: set.create_action("button_y", "Y", &[])?,
            menu: set.create_action("menu", "Menu", &[])?,
            left_click: set.create_action("left_stick_click", "Left stick click", &[])?,
            right_click: set.create_action("right_stick_click", "Right stick click", &[])?,
            aims: [
                set.create_action("left_aim", "Left aim", &[])?,
                set.create_action("right_aim", "Right aim", &[])?,
            ],
            haptics: [
                set.create_action("left_haptic", "Left vibration", &[])?,
                set.create_action("right_haptic", "Right vibration", &[])?,
            ],
            set,
        };
        let path = |p: &str| instance.string_to_path(p);
        let c = &controls;
        instance.suggest_interaction_profile_bindings(
            path("/interaction_profiles/oculus/touch_controller")?,
            &[
                xr::Binding::new(&c.left_stick, path("/user/hand/left/input/thumbstick")?),
                xr::Binding::new(&c.right_stick, path("/user/hand/right/input/thumbstick")?),
                xr::Binding::new(
                    &c.left_trigger,
                    path("/user/hand/left/input/trigger/value")?,
                ),
                xr::Binding::new(
                    &c.right_trigger,
                    path("/user/hand/right/input/trigger/value")?,
                ),
                xr::Binding::new(&c.left_grip, path("/user/hand/left/input/squeeze/value")?),
                xr::Binding::new(&c.right_grip, path("/user/hand/right/input/squeeze/value")?),
                xr::Binding::new(&c.a, path("/user/hand/right/input/a/click")?),
                xr::Binding::new(&c.b, path("/user/hand/right/input/b/click")?),
                xr::Binding::new(&c.x, path("/user/hand/left/input/x/click")?),
                xr::Binding::new(&c.y, path("/user/hand/left/input/y/click")?),
                xr::Binding::new(&c.menu, path("/user/hand/left/input/menu/click")?),
                xr::Binding::new(
                    &c.left_click,
                    path("/user/hand/left/input/thumbstick/click")?,
                ),
                xr::Binding::new(
                    &c.right_click,
                    path("/user/hand/right/input/thumbstick/click")?,
                ),
                xr::Binding::new(&c.aims[0], path("/user/hand/left/input/aim/pose")?),
                xr::Binding::new(&c.aims[1], path("/user/hand/right/input/aim/pose")?),
                xr::Binding::new(&c.haptics[0], path("/user/hand/left/output/haptic")?),
                xr::Binding::new(&c.haptics[1], path("/user/hand/right/output/haptic")?),
            ],
        )?;
        Ok(controls)
    }

    fn read(&self, session: &xr::Session<xr::Vulkan>) -> Result<Controllers> {
        session.sync_actions(&[xr::ActiveActionSet::new(&self.set)])?;
        let any = xr::Path::NULL;
        let stick = |action: &xr::Action<xr::Vector2f>| -> Result<[f32; 2]> {
            let v = action.state(session, any)?.current_state;
            Ok([v.x, v.y])
        };
        let value = |action: &xr::Action<f32>| -> Result<f32> {
            Ok(action.state(session, any)?.current_state)
        };
        let held = |action: &xr::Action<bool>| -> Result<bool> {
            Ok(action.state(session, any)?.current_state)
        };
        Ok(Controllers {
            left_stick: stick(&self.left_stick)?,
            right_stick: stick(&self.right_stick)?,
            triggers: [value(&self.left_trigger)?, value(&self.right_trigger)?],
            grips: [held(&self.left_grip)?, held(&self.right_grip)?],
            a: held(&self.a)?,
            b: held(&self.b)?,
            x: held(&self.x)?,
            y: held(&self.y)?,
            menu: held(&self.menu)?,
            stick_clicks: [held(&self.left_click)?, held(&self.right_click)?],
        })
    }
}

/// Where the laser meets the menu panel: 0..1 across and down, and whether the trigger is pulled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    pub at: [f32; 2],
    pub click: bool,
    /// The pointing hand's grip: the right mouse button (split a stack, place one).
    pub right: bool,
    /// The other hand's trigger: Shift (move a whole stack across).
    pub shift: bool,
}

struct Laser {
    at: Option<[f32; 2]>,
    beam: xr::Posef,
    dot: xr::Posef,
    length: f32,
}

const BEAM_WIDTH: f32 = 0.004;
/// How far ahead of the eyes the comfort vignette's quad sits, in metres.
const VIGNETTE_DISTANCE: f32 = 0.5;
const DOT_SIZE: f32 = 0.02;
/// How far the beam reaches when it points past the panel, in metres.
const LASER_REACH: f32 = 3.0;
const BEAM_COLOR: wgpu::Color = wgpu::Color {
    r: 0.35,
    g: 0.85,
    b: 1.0,
    a: 1.0,
};

fn v3(v: xr::Vector3f) -> [f32; 3] {
    [v.x, v.y, v.z]
}
fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn len(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn conjugate(q: xr::Quaternionf) -> xr::Quaternionf {
    xr::Quaternionf {
        x: -q.x,
        y: -q.y,
        z: -q.z,
        w: q.w,
    }
}
fn quat_mul(a: xr::Quaternionf, b: xr::Quaternionf) -> xr::Quaternionf {
    xr::Quaternionf {
        w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        x: a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        y: a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        z: a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
    }
}
/// `v` turned by the unit quaternion `q`.
fn rotate(q: xr::Quaternionf, v: [f32; 3]) -> [f32; 3] {
    let u = [q.x, q.y, q.z];
    let t = scale(cross(u, v), 2.0);
    add(add(v, scale(t, q.w)), cross(u, t))
}
/// The rotation whose columns are the orthonormal axes `x`, `y`, `z`.
fn quat_from_axes(x: [f32; 3], y: [f32; 3], z: [f32; 3]) -> xr::Quaternionf {
    let (m00, m11, m22) = (x[0], y[1], z[2]);
    let trace = m00 + m11 + m22;
    let (w, qx, qy, qz) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        (
            0.25 * s,
            (y[2] - z[1]) / s,
            (z[0] - x[2]) / s,
            (x[1] - y[0]) / s,
        )
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        (
            (y[2] - z[1]) / s,
            0.25 * s,
            (y[0] + x[1]) / s,
            (z[0] + x[2]) / s,
        )
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        (
            (z[0] - x[2]) / s,
            (y[0] + x[1]) / s,
            0.25 * s,
            (z[1] + y[2]) / s,
        )
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        (
            (x[1] - y[0]) / s,
            (z[0] + x[2]) / s,
            (z[1] + y[2]) / s,
            0.25 * s,
        )
    };
    xr::Quaternionf {
        x: qx,
        y: qy,
        z: qz,
        w,
    }
}
