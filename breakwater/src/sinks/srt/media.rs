//! wgpu owns the Vulkan device. FFmpeg owns the shared color attachment and its
//! timeline semaphore. Only the main thread submits work to this device.
use std::ffi::{CStr, c_char, c_int, c_void};

use ash::{khr, vk};
use color_eyre::eyre::{self, ContextCompat, ensure};
use eframe::wgpu::{self, TextureUses, hal, hal::api::Vulkan};

use super::{Codec, Encoder, SrtSinkCliArgs};

#[repr(C)]
struct Config {
    instance: vk::Instance,
    physical: vk::PhysicalDevice,
    device: vk::Device,
    extensions: *const *const c_char,
    num_extensions: u32,
    graphics: u32,
    video: u32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    max_bitrate: u32,
    nvenc: bool,
    hevc: bool,
}

unsafe extern "C" {
    fn bw_open(
        out: *mut *mut c_void,
        config: *const Config,
        image: *mut vk::Image,
        sem: *mut vk::Semaphore,
    ) -> c_int;
    fn bw_output(p: *mut c_void, name: *const c_char, x: u32, y: u32, w: u32, h: u32) -> c_int;
    fn bw_listen(
        p: *mut c_void,
        ip: *const c_char,
        port: u16,
        latency: i32,
        secret: *const u8,
        len: i32,
    ) -> c_int;
    fn bw_timeline(p: *mut c_void) -> u64;
    fn bw_encode(p: *mut c_void, tick: i64) -> c_int;
    fn bw_close(p: *mut c_void);
    fn av_strerror(err: c_int, buf: *mut c_char, len: usize) -> c_int;
    fn srt_getlasterror_str() -> *const c_char;
}

fn check(code: i32) -> eyre::Result<()> {
    if code < 0 {
        let mut buf = [0; 128];
        // av_strerror writes a nul-terminated description even for unknown codes.
        unsafe {
            av_strerror(code, buf.as_mut_ptr(), buf.len());
            eyre::bail!(
                "FFmpeg: {} ({code})",
                CStr::from_ptr(buf.as_ptr()).to_string_lossy()
            );
        }
    }
    Ok(())
}

struct Native(*mut c_void);

impl Drop for Native {
    fn drop(&mut self) {
        // Also releases partially initialized pipelines before a backend retry.
        unsafe { bw_close(self.0) };
    }
}

pub(super) struct Pipeline {
    // Drop views before the FFmpeg image, and FFmpeg before the device.
    pub view: wgpu::TextureView,
    target: wgpu::Texture,
    native: Native,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    semaphore: vk::Semaphore,
    state: TextureUses,
}

impl Pipeline {
    pub fn new(
        adapter: &wgpu::Adapter,
        args: &SrtSinkCliArgs,
        [width, height]: [u32; 2],
        fps: u32,
        backend: Encoder,
    ) -> eyre::Result<Self> {
        // FFmpeg 9.1 scale_vulkan selects an unsupported swscale path if either
        // dimension is unchanged (fixed upstream in 30c7995759). Crop off the border.
        let pad = if backend == Encoder::Vulkan { 2 } else { 0 };
        let size = wgpu::Extent3d {
            width: width + pad,
            height: height + pad,
            depth_or_array_layers: 1,
        };
        let gpu = open_device(adapter, backend, args.codec, size)?;
        let names: Vec<_> = gpu.extensions.iter().map(|s| s.as_ptr()).collect();
        let config = Config {
            instance: gpu.instance,
            physical: gpu.physical,
            device: gpu.raw,
            extensions: names.as_ptr(),
            num_extensions: names.len() as u32,
            graphics: gpu.graphics,
            video: gpu.video,
            width: size.width,
            height: size.height,
            fps,
            bitrate: args.bitrate,
            max_bitrate: args.max_bitrate,
            nvenc: backend == Encoder::Nvenc,
            hevc: args.codec == Codec::H265,
        };
        let mut native = Native(std::ptr::null_mut());
        let mut image = vk::Image::null();
        let mut semaphore = vk::Semaphore::null();
        // The native side copies the config, extension list and stream names.
        check(unsafe {
            bw_open(
                &raw mut native.0,
                &raw const config,
                &raw mut image,
                &raw mut semaphore,
            )
        })?;
        for output in &args.outputs {
            let r = output.rect;
            check(unsafe {
                bw_output(
                    native.0,
                    output.name.as_ptr(),
                    r.x as u32,
                    r.y as u32,
                    r.width as u32,
                    r.height as u32,
                )
            })
            .map_err(|e| e.wrap_err(format!("SRT output {:?}", output.name)))?;
        }

        // CUDA interop returns the image in GENERAL, scale_vulkan in SHADER_READ_ONLY_OPTIMAL.
        let (state, usage) = if config.nvenc {
            (
                TextureUses::STORAGE_WRITE_ONLY,
                wgpu::TextureUsages::STORAGE_BINDING,
            )
        } else {
            (TextureUses::RESOURCE, wgpu::TextureUsages::TEXTURE_BINDING)
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("SRT composite"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | usage,
            view_formats: &[],
        };
        // The image belongs to this device's AVFrame. Pipeline keeps it alive
        // until all submissions finish; each render pass clears its contents.
        let target = unsafe {
            let raw = gpu.device.as_hal::<Vulkan>().unwrap().texture_from_raw(
                image,
                &hal::TextureDescriptor {
                    label: desc.label,
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: desc.dimension,
                    format: desc.format,
                    usage: TextureUses::COLOR_TARGET | state,
                    memory_flags: hal::MemoryFlags::empty(),
                    view_formats: vec![],
                },
                Some(Box::new(|| {})),
                hal::vulkan::TextureMemory::External,
            );
            gpu.device
                .create_texture_from_hal::<Vulkan>(raw, &desc, TextureUses::UNINITIALIZED)
        };
        Ok(Self {
            view: target.create_view(&wgpu::TextureViewDescriptor::default()),
            target,
            native,
            device: gpu.device,
            queue: gpu.queue,
            semaphore,
            state,
        })
    }

    pub fn listen(&self, args: &SrtSinkCliArgs, secret: &str) -> eyre::Result<()> {
        let ip = std::ffi::CString::new(args.listen.ip().to_string())?;
        // The validated passphrase is borrowed only for srt_setsockflag.
        unsafe {
            if bw_listen(
                self.native.0,
                ip.as_ptr(),
                args.listen.port(),
                args.latency,
                secret.as_ptr(),
                secret.len() as i32,
            ) < 0
            {
                eyre::bail!(
                    "SRT listen {}: {}",
                    args.listen,
                    CStr::from_ptr(srt_getlasterror_str()).to_string_lossy()
                );
            }
        }
        Ok(())
    }

    pub fn submit(
        &self,
        mut encoder: wgpu::CommandEncoder,
        extra: Vec<wgpu::CommandBuffer>,
    ) -> eyre::Result<()> {
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.target,
                selector: None,
                state: self.state,
            }),
        );
        let commands = encoder.finish();
        // Single producer: the next submit waits for FFmpeg's last use and signals
        // the next value of this same AVVkFrame's timeline for the filters.
        unsafe {
            let value = bw_timeline(self.native.0);
            let queue = self.queue.as_hal::<Vulkan>().unwrap();
            queue.add_wait_semaphore(
                self.semaphore,
                Some(value),
                vk::PipelineStageFlags::ALL_COMMANDS,
            );
            queue.add_signal_semaphore(self.semaphore, Some(value + 1));
        }
        self.queue.submit(extra.into_iter().chain([commands]));
        self.device.poll(wgpu::PollType::Poll)?;
        Ok(())
    }

    pub fn encode(&mut self, tick: i64) -> eyre::Result<()> {
        // Exactly one call after each render submit.
        check(unsafe { bw_encode(self.native.0, tick) })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    instance: vk::Instance,
    physical: vk::PhysicalDevice,
    raw: vk::Device,
    extensions: Vec<&'static CStr>,
    graphics: u32,
    video: u32,
}

fn open_device(
    adapter: &wgpu::Adapter,
    backend: Encoder,
    codec: Codec,
    size: wgpu::Extent3d,
) -> eyre::Result<Gpu> {
    let desc = wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
        ..Default::default()
    };
    ensure!(
        size.width.max(size.height) <= desc.required_limits.max_texture_dimension_2d,
        "canvas exceeds Vulkan device limits"
    );
    // The adapter guard holds the instance throughout native device creation.
    let a = unsafe { adapter.as_hal::<Vulkan>() }.context("SRT needs Vulkan")?;
    let instance = a.shared_instance().raw_instance();
    let physical = a.raw_physical_device();
    let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
    let family = |flags| {
        families
            .iter()
            .position(|q| q.queue_flags.contains(flags))
            .map(|i| i as u32)
    };
    let graphics = family(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
        .context("no graphics + compute queue")?;
    let mut extensions = a.required_device_extensions(desc.required_features);
    let video = if backend == Encoder::Vulkan {
        extensions.extend([
            khr::push_descriptor::NAME,
            khr::video_queue::NAME,
            khr::video_encode_queue::NAME,
            khr::video_maintenance1::NAME,
            if codec == Codec::H264 {
                khr::video_encode_h264::NAME
            } else {
                khr::video_encode_h265::NAME
            },
        ]);
        family(vk::QueueFlags::VIDEO_ENCODE_KHR).context("no Vulkan Video encode queue")?
    } else {
        ensure!(
            extensions.contains(&khr::external_memory_fd::NAME),
            "missing Vulkan external memory support"
        );
        extensions.push(khr::external_semaphore_fd::NAME);
        graphics
    };
    let raw = create_device(instance, physical, &extensions, graphics, video)?;
    let handle = raw.handle();
    // Both the device and queue come from this adapter, and the extension list
    // includes all the requirements of wgpu's default feature set.
    let (device, queue) = unsafe {
        let open = a.device_from_raw(
            raw,
            None,
            &extensions,
            desc.required_features,
            &desc.required_limits,
            &desc.memory_hints,
            graphics,
            0,
        )?;
        adapter.create_device_from_hal::<Vulkan>(open, &desc)?
    };
    Ok(Gpu {
        device,
        queue,
        instance: instance.handle(),
        physical,
        raw: handle,
        extensions,
        graphics,
        video,
    })
}

fn create_device(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    extensions: &[&CStr],
    graphics: u32,
    video: u32,
) -> eyre::Result<ash::Device> {
    let names: Vec<_> = extensions.iter().map(|e| e.as_ptr()).collect();
    let queue_info = |i| {
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(i)
            .queue_priorities(&[1.0])
    };
    let mut queues = vec![queue_info(graphics)];
    if video != graphics {
        queues.push(queue_info(video));
    }
    // Include the Vulkan 1.1–1.3 features used by both wgpu and libavfilter.
    let mut f11 = vk::PhysicalDeviceVulkan11Features::default();
    let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut maintenance = vk::PhysicalDeviceVideoMaintenance1FeaturesKHR::default();
    let mut robust = vk::PhysicalDeviceRobustness2FeaturesEXT::default();
    let mut features = vk::PhysicalDeviceFeatures2::default()
        .push_next(&mut f11)
        .push_next(&mut f12)
        .push_next(&mut f13);
    if extensions.contains(&ash::ext::robustness2::NAME) {
        features = features.push_next(&mut robust);
    }
    if extensions.contains(&khr::video_maintenance1::NAME) {
        features = features.push_next(&mut maintenance);
    }
    // Only enable supported features. wgpu assumes ownership of the resulting device.
    unsafe {
        ensure!(
            instance
                .get_physical_device_properties(physical)
                .api_version
                >= vk::API_VERSION_1_3,
            "Vulkan 1.3 required"
        );
        instance.get_physical_device_features2(physical, &mut features);
        let create = vk::DeviceCreateInfo::default()
            .enabled_extension_names(&names)
            .queue_create_infos(&queues)
            .push_next(&mut features);
        Ok(instance.create_device(physical, &create, None)?)
    }
}
