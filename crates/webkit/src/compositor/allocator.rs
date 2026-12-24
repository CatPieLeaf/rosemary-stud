//! The images a composed window is drawn into and shared from.
//!
//! smithay's `VulkanAllocator` never chooses a memory type: every image goes
//! into type 0, whether or not the image may live there.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;

use ash::{ext, khr, vk};
use smithay::backend::allocator::Modifier;
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::vulkan::{PhysicalDevice, version::Version};

use super::gpu::FORMAT as FOURCC;

/// Vulkan's name for `FOURCC`.
const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

const USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw() | vk::ImageUsageFlags::SAMPLED.as_raw(),
);
const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

struct Device {
    device: ash::Device,
    memory_fd: khr::external_memory_fd::Device,
    drm_modifier: ext::image_drm_format_modifier::Device,
    /// Holds the instance the device was made from.
    physical: PhysicalDevice,
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: every image holds this device, so none is left.
        unsafe { self.device.destroy_device(None) };
    }
}

pub struct Allocator(Arc<Device>);

/// An image and the memory it alone is bound to.
pub struct Image {
    device: Arc<Device>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    pub dmabuf: Dmabuf,
}

impl Drop for Image {
    fn drop(&mut self) {
        destroy(&self.device.device, self.image, self.memory);
    }
}

fn destroy(device: &ash::Device, image: vk::Image, memory: vk::DeviceMemory) {
    // SAFETY: handles of this device's or null, which no queue has used.
    unsafe {
        device.destroy_image(image, None);
        device.free_memory(memory, None);
    }
}

/// The memory type to put an image in: one its `allowed` bits name, on the
/// GPU where there is one.
fn memory_type(types: &[vk::MemoryType], allowed: u32) -> Option<u32> {
    let mut usable = (0..types.len() as u32).filter(|at| allowed & (1 << at) != 0);
    let local = |at: &u32| {
        types[*at as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
    };
    usable.clone().find(local).or_else(|| usable.next())
}

impl Allocator {
    pub fn new(physical: &PhysicalDevice) -> Result<Self, String> {
        let mut extensions = vec![
            khr::external_memory_fd::NAME.as_ptr(),
            ext::external_memory_dma_buf::NAME.as_ptr(),
            ext::image_drm_format_modifier::NAME.as_ptr(),
        ];
        if physical.api_version() < Version::VERSION_1_2 {
            extensions.push(khr::image_format_list::NAME.as_ptr());
        }
        let queues = [vk::DeviceQueueCreateInfo::default().queue_priorities(&[0.0])];
        let info = vk::DeviceCreateInfo::default()
            .enabled_extension_names(&extensions)
            .queue_create_infos(&queues);
        let instance = physical.instance().handle();
        // SAFETY: a physical device of this live instance. A device it cannot
        // make, for want of an extension, is an error.
        let device = unsafe { instance.create_device(physical.handle(), &info, None) }
            .map_err(|error| format!("vkCreateDevice failed with {error:?}"))?;
        Ok(Allocator(Arc::new(Device {
            memory_fd: khr::external_memory_fd::Device::new(instance, &device),
            drm_modifier: ext::image_drm_format_modifier::Device::new(instance, &device),
            device,
            physical: physical.clone(),
        })))
    }

    /// Whether an image of this size and modifier can be made and shared.
    fn exportable(&self, width: u32, height: u32, modifier: u64) -> bool {
        let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut handle = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(DMA_BUF);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(FORMAT)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(USAGE)
            .push_next(&mut drm)
            .push_next(&mut handle);
        let mut external = vk::ExternalImageFormatProperties::default();
        let mut found = vk::ImageFormatProperties2::default().push_next(&mut external);
        let physical = &self.0.physical;
        // SAFETY: a physical device of a live instance, asked about a format
        // through well-formed structures.
        let answered = unsafe {
            physical
                .instance()
                .handle()
                .get_physical_device_image_format_properties2(physical.handle(), &info, &mut found)
        };
        let extent = found.image_format_properties.max_extent;
        answered.is_ok()
            && extent.width >= width
            && extent.height >= height
            && external
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
    }

    pub fn create(&self, width: u32, height: u32, modifiers: &[Modifier]) -> Result<Image, String> {
        let modifiers: Vec<u64> = modifiers
            .iter()
            .map(|&modifier| u64::from(modifier))
            .filter(|&modifier| self.exportable(width, height, modifier))
            .collect();
        if modifiers.is_empty() {
            return Err(format!("no modifier can be shared at {width}x{height}"));
        }
        let device = &self.0.device;
        let mut listed =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(USAGE)
            .push_next(&mut listed)
            .push_next(&mut external);
        // SAFETY: a well-formed create info on this live device.
        let image = unsafe { device.create_image(&info, None) }
            .map_err(|error| format!("vkCreateImage failed with {error:?}"))?;
        let mut memory = vk::DeviceMemory::null();
        match self.fill(image, &mut memory, width, height) {
            Ok(dmabuf) => Ok(Image {
                device: self.0.clone(),
                image,
                memory,
                dmabuf,
            }),
            Err(why) => {
                destroy(device, image, memory);
                Err(why)
            }
        }
    }

    /// Give `image` memory, left in `memory` for the caller to free even when
    /// a later step fails, and share it.
    fn fill(
        &self,
        image: vk::Image,
        memory: &mut vk::DeviceMemory,
        width: u32,
        height: u32,
    ) -> Result<Dmabuf, String> {
        let Device {
            device,
            memory_fd,
            drm_modifier,
            physical,
        } = &*self.0;
        let instance = physical.instance().handle();
        // SAFETY: a physical device of this live instance.
        let types = unsafe { instance.get_physical_device_memory_properties(physical.handle()) };
        // SAFETY: an image of this device's.
        let needs = unsafe { device.get_image_memory_requirements(image) };
        let at = memory_type(types.memory_types_as_slice(), needs.memory_type_bits)
            .ok_or("no memory type the image may live in")?;
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(at)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        // SAFETY: a type the image allows, of the size it asks for.
        *memory = unsafe { device.allocate_memory(&info, None) }
            .map_err(|error| format!("vkAllocateMemory failed with {error:?}"))?;
        // SAFETY: a fresh image and the memory made for it.
        unsafe { device.bind_image_memory(image, *memory, 0) }
            .map_err(|error| format!("vkBindImageMemory failed with {error:?}"))?;

        let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: an image made with a modifier list.
        unsafe { drm_modifier.get_image_drm_format_modifier_properties(image, &mut chosen) }
            .map_err(|error| format!("the image's modifier is unknown: {error:?}"))?;
        let chosen = chosen.drm_format_modifier;
        let planes = physical
            .get_format_modifier_properties(FORMAT)
            .map_err(|error| format!("no format modifiers: {error}"))?
            .into_iter()
            .find(|entry| entry.drm_format_modifier == chosen)
            .map(|entry| entry.drm_format_modifier_plane_count)
            .ok_or("the image has a modifier its format does not list")?;

        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(*memory)
            .handle_type(DMA_BUF);
        // SAFETY: memory allocated to be exported as a dma-buf.
        let fd = unsafe { memory_fd.get_memory_fd(&info) }
            .map_err(|error| format!("vkGetMemoryFdKHR failed with {error:?}"))?;
        // SAFETY: the call above gave us the descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut shared = Dmabuf::builder(
            (width as i32, height as i32),
            FOURCC,
            Modifier::from(chosen),
            DmabufFlags::empty(),
        );
        let aspects = [
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
        ];
        for (plane, aspect) in (0..planes).zip(aspects) {
            let of = vk::ImageSubresource::default().aspect_mask(aspect);
            // SAFETY: a memory plane the image's modifier has.
            let layout = unsafe { device.get_image_subresource_layout(image, of) };
            let fd = fd
                .try_clone()
                .map_err(|error| format!("the descriptor cannot be duplicated: {error}"))?;
            shared.add_plane(fd, plane, layout.offset as u32, layout.row_pitch as u32);
        }
        if let Ok(Some(node)) = physical.render_node() {
            shared.set_node(node);
        }
        shared.build().ok_or_else(|| "a buffer of no planes".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_goes_only_into_memory_it_allows() {
        let of = |flags| vk::MemoryType::default().property_flags(flags);
        let host = of(vk::MemoryPropertyFlags::empty());
        let local = of(vk::MemoryPropertyFlags::DEVICE_LOCAL);
        let types = [host, host, local, local];
        assert_eq!(memory_type(&types, 0b1111), Some(2));
        assert_eq!(memory_type(&types, 0b1010), Some(3));
        assert_eq!(memory_type(&types, 0b0010), Some(1));
        assert_eq!(memory_type(&types, 0), None);
    }
}
