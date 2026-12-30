//! What a log needs to trace a lost device: the driver's own report, and the shaders of
//! the work which had not finished.
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, MutexGuard, atomic::Ordering};

use ash::vk::{self, Handle};

use super::Gpu;
use crate::hash::FastMap;

/// The shaders of a device's pipelines, and which submissions use them.
#[derive(Default)]
pub(crate) struct Shaders(Mutex<Known>);

#[derive(Default)]
struct Known {
    /// By handle, which a later object may reuse: its name then replaces this one.
    modules: FastMap<u64, String>,
    pipelines: FastMap<u64, String>,
    /// Oldest first, with every pipeline each one bound.
    in_flight: VecDeque<(u64, Vec<vk::Pipeline>)>,
    /// Pipelines destroyed, each kept until the newest submission of that time is done.
    freed: Vec<(u64, String)>,
}

impl Shaders {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hash finds the shader again among the translated ones.
    pub(super) fn module(&self, module: vk::ShaderModule, entry: &str, words: &[u32]) {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        words.hash(&mut hash);
        let name = format!("{entry} {:016x} ({} words)", hash.finish(), words.len());
        self.known().modules.insert(module.as_raw(), name);
    }

    pub(crate) fn pipeline(&self, pipeline: vk::Pipeline, stages: &[vk::ShaderModule]) {
        let mut known = self.known();
        let name = stages
            .iter()
            .filter_map(|module| known.modules.get(&module.as_raw()).cloned())
            .collect::<Vec<_>>()
            .join(" + ");
        known.pipelines.insert(pipeline.as_raw(), name);
    }

    pub(crate) fn submitted(&self, serial: u64, pipelines: Vec<vk::Pipeline>) {
        self.known().in_flight.push_back((serial, pipelines));
    }

    pub(crate) fn finished(&self, serial: u64) {
        let mut known = self.known();
        known.in_flight.retain(|(other, _)| *other != serial);
        known.freed.retain(|(until, _)| *until > serial);
    }

    /// `pipeline` is about to be destroyed: its name, if work on the device still uses it.
    fn destroyed(&self, pipeline: vk::Pipeline) -> Option<String> {
        let mut known = self.known();
        let name = known.pipelines.remove(&pipeline.as_raw())?;
        let (newest, _) = known.in_flight.back()?;
        let newest = *newest;
        known.freed.push((newest, name.clone()));
        known
            .in_flight
            .iter()
            .any(|(_, used)| used.contains(&pipeline))
            .then_some(name)
    }

    fn report(&self) -> Vec<String> {
        let known = self.known();
        let mut lines = Vec::new();
        let mut listed = crate::hash::FastMap::default();
        for (serial, pipelines) in &known.in_flight {
            let mut used = Vec::new();
            for pipeline in pipelines {
                let next = listed.len();
                let number = *listed.entry(pipeline.as_raw()).or_insert_with(|| {
                    let name = known.pipelines.get(&pipeline.as_raw());
                    lines.push(format!(
                        "shader {next}: {}",
                        name.map_or("destroyed", String::as_str)
                    ));
                    next
                });
                if !used.contains(&number) {
                    used.push(number);
                }
            }
            lines.push(format!("unfinished work {serial} used shaders {used:?}"));
        }
        for (_, name) in &known.freed {
            lines.push(format!("freed just before: {name}"));
        }
        lines
    }
}

impl Gpu {
    /// Every pipeline a guest's shaders are compiled into is destroyed here.
    pub(crate) fn destroy_pipeline(&self, pipeline: vk::Pipeline) {
        if let Some(name) = self.shaders.destroyed(pipeline)
            && !self.lost.load(Ordering::Acquire)
        {
            super::report_once(format!(
                "a shader was freed while the GPU still used it: {name}"
            ));
        }
        // SAFETY: the caller gives up a pipeline of this device's.
        unsafe { self.device.destroy_pipeline(pipeline, None) };
    }

    /// Writes what is known of a device loss to the log, once per loss.
    pub(crate) fn report_fault(&self) {
        for line in self.driver_fault().into_iter().chain(self.shaders.report()) {
            eprintln!("rosemary: Metal: GPU fault: {line}");
        }
    }

    /// `VK_EXT_device_fault`'s report.
    fn driver_fault(&self) -> Vec<String> {
        let Some(api) = &self.device_fault else {
            return vec!["the driver offers no report".into()];
        };
        let query = api.fp().get_device_fault_info_ext;
        let mut counts = vk::DeviceFaultCountsEXT::default();
        // SAFETY: the device is lost and has the feature; a null report asks for counts.
        let counted = unsafe { query(api.device(), &mut counts, std::ptr::null_mut()) };
        if counted != vk::Result::SUCCESS {
            return vec![format!("the driver's report failed with {counted:?}")];
        }
        let mut addresses =
            vec![vk::DeviceFaultAddressInfoEXT::default(); counts.address_info_count as usize];
        let mut vendor =
            vec![vk::DeviceFaultVendorInfoEXT::default(); counts.vendor_info_count as usize];
        // The binary dump needs a feature of its own, which is not enabled.
        counts.vendor_binary_size = 0;
        let mut info = vk::DeviceFaultInfoEXT {
            p_address_infos: addresses.as_mut_ptr(),
            p_vendor_infos: vendor.as_mut_ptr(),
            ..Default::default()
        };
        // SAFETY: as above, and both arrays hold as many entries as `counts` says.
        let read = unsafe { query(api.device(), &mut counts, &mut info) };
        if read != vk::Result::SUCCESS && read != vk::Result::INCOMPLETE {
            return vec![format!("the driver's report failed with {read:?}")];
        }
        let text = |chars: &[std::ffi::c_char]| {
            let bytes: Vec<u8> = chars
                .iter()
                .map(|&c| c as u8)
                .take_while(|&c| c != 0)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let mut lines = vec![format!("the driver says: {}", text(&info.description))];
        for address in addresses.iter().take(counts.address_info_count as usize) {
            lines.push(format!(
                "address {:#x} (within {:#x}): {:?}",
                address.reported_address, address.address_precision, address.address_type
            ));
        }
        for vendor in vendor.iter().take(counts.vendor_info_count as usize) {
            lines.push(format!(
                "{}: code {:#x}, data {:#x}",
                text(&vendor.description),
                vendor.vendor_fault_code,
                vendor.vendor_fault_data
            ));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loss_names_the_shaders_of_unfinished_work() {
        let shaders = Shaders::default();
        let (vertex, fragment) = (vk::ShaderModule::from_raw(1), vk::ShaderModule::from_raw(2));
        shaders.module(vertex, "vs", &[1]);
        shaders.module(fragment, "fs", &[2, 3]);
        let [done, running, idle] = [10, 11, 12].map(vk::Pipeline::from_raw);
        shaders.pipeline(done, &[vertex]);
        shaders.pipeline(running, &[vertex, fragment]);
        shaders.pipeline(idle, &[fragment]);
        shaders.submitted(1, vec![done]);
        shaders.submitted(2, vec![running, running]);
        shaders.finished(1);
        assert_eq!(shaders.destroyed(done), None);
        assert_eq!(shaders.destroyed(idle), None);
        let report = shaders.report();
        assert!(report[0].starts_with("shader 0: vs ") && report[0].contains(" + fs "));
        assert_eq!(report[1], "unfinished work 2 used shaders [0]");
        assert_eq!(report.len(), 4);
        // Freed while in use: named at once, and still in the report.
        assert!(shaders.destroyed(running).is_some());
        assert_eq!(shaders.report()[0], "shader 0: destroyed");
        shaders.finished(2);
        assert!(shaders.report().is_empty());
    }
}
