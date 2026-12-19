use cpal::{
    traits::{DeviceTrait, HostTrait},
    Device, ErrorKind, SampleFormat, SupportedStreamConfig, SupportedStreamConfigRange,
};
use serde::Serialize;

#[derive(Default)]
pub(super) struct CallbackPriority {
    #[cfg(windows)]
    registration: Option<usize>,
}

impl CallbackPriority {
    pub(super) fn enter(&mut self) {
        #[cfg(windows)]
        if self.registration.is_none() {
            use windows_sys::{core::w, Win32::System::Threading::AvSetMmThreadCharacteristicsW};
            let mut index = 0;
            // SAFETY: The task name is null-terminated and index is valid for this call.
            let registration = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) };
            self.registration = Some(registration as usize);
        }
    }
}

#[cfg(windows)]
impl Drop for CallbackPriority {
    fn drop(&mut self) {
        if let Some(registration) = self.registration.filter(|&handle| handle != 0) {
            use windows_sys::Win32::System::Threading::AvRevertMmThreadCharacteristics;
            // SAFETY: WASAPI runs and drops the callback on the same stream thread.
            unsafe { AvRevertMmThreadCharacteristics(registration as _) };
        }
    }
}

#[derive(Serialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Serialize)]
pub struct AudioDevices {
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
}

fn endpoints(input: bool) -> Result<Vec<DeviceInfo>, String> {
    let host = cpal::default_host();
    let devices = if input {
        host.input_devices()
    } else {
        host.output_devices()
    }
    .map_err(|error| error.to_string())?;
    Ok(devices
        .filter_map(|device| {
            Some(DeviceInfo {
                id: device.id().ok()?.to_string(),
                name: device.description().ok()?.name().to_owned(),
            })
        })
        .collect())
}

pub(super) fn enumerate() -> Result<AudioDevices, String> {
    Ok(AudioDevices {
        inputs: endpoints(true)?,
        outputs: endpoints(false)?,
    })
}

pub(super) fn select(id: &str, input: bool) -> Result<Device, String> {
    let kind = if input { "麦克风" } else { "播放设备" };
    let host = cpal::default_host();
    if id.is_empty() {
        let device = if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
        return device.ok_or_else(|| format!("系统没有可用的{kind}"));
    }
    id.parse()
        .ok()
        .and_then(|id| host.device_by_id(&id))
        .filter(|device| {
            if input {
                device.supports_input()
            } else {
                device.supports_output()
            }
        })
        .ok_or_else(|| format!("选定的{kind}已断开，请重新选择"))
}

// Some WASAPI drivers report a float mix format but only accept integer PCM
// when a client opens the stream. Probe alternatives only after that rejection.
pub(super) fn open_stream<T>(
    device: &Device,
    input: bool,
    mut build: impl FnMut(&SupportedStreamConfig) -> Result<T, cpal::Error>,
) -> Result<T, String> {
    let kind = if input { "麦克风" } else { "扬声器" };
    let description = device.description().ok();
    let name = description
        .as_ref()
        .map_or("未知设备", |device| device.name());
    let default = if input {
        device.default_input_config()
    } else {
        device.default_output_config()
    }
    .map_err(|e| format!("无法读取{kind}「{name}」的默认音频格式：{e}"))?;
    let describe = |error| format!("无法打开{kind}「{name}」：{error}");
    match build(&default) {
        Ok(stream) => return Ok(stream),
        Err(error) if error.kind() == ErrorKind::UnsupportedConfig => (),
        Err(other) => return Err(describe(other)),
    }
    let supported = if input {
        device.supported_input_configs().map(Iterator::collect)
    } else {
        device.supported_output_configs().map(Iterator::collect)
    }
    .map_err(|e| format!("无法查询{kind}「{name}」兼容的音频格式：{e}"))?;
    for config in fallback_configs(&default, supported) {
        match build(&config) {
            Ok(stream) => return Ok(stream),
            Err(error) if error.kind() == ErrorKind::UnsupportedConfig => continue,
            Err(other) => return Err(describe(other)),
        }
    }
    Err(format!(
        "{kind}「{name}」拒绝了可用的音频格式，请在软件设置的「声音」中选择其他设备。"
    ))
}

fn fallback_configs(
    default: &SupportedStreamConfig,
    supported: Vec<SupportedStreamConfigRange>,
) -> Vec<SupportedStreamConfig> {
    let mut configs: Vec<_> = supported
        .into_iter()
        .map(|range| {
            let rate = default
                .sample_rate()
                .clamp(range.min_sample_rate(), range.max_sample_rate());
            range.with_sample_rate(rate)
        })
        .filter(|c| c != default)
        .collect();
    configs.sort_by_key(|c| {
        (
            c.channels().abs_diff(default.channels()),
            c.sample_rate().abs_diff(default.sample_rate()),
            match c.sample_format() {
                SampleFormat::F32 => 0,
                SampleFormat::I32 => 1,
                SampleFormat::I16 => 2,
                SampleFormat::I64 => 3,
                _ => 4,
            },
        )
    });
    configs.dedup();
    configs
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SupportedBufferSize;

    #[test]
    fn mono_usb_speaker_falls_back_to_i16_at_its_native_rate_before_u8() {
        let native = 48_000;
        let range = |rate, format| {
            SupportedStreamConfigRange::new(1, rate, rate, SupportedBufferSize::Unknown, format)
        };
        let float = range(native, SampleFormat::F32);
        let fallback = fallback_configs(
            &float.with_sample_rate(native),
            vec![
                range(native, SampleFormat::U8),
                float,
                range(44_100, SampleFormat::I16),
                range(native, SampleFormat::I16),
            ],
        );
        assert_eq!(
            fallback
                .iter()
                .map(|c| (c.channels(), c.sample_rate(), c.sample_format()))
                .collect::<Vec<_>>(),
            [
                (1, 48_000, SampleFormat::I16),
                (1, 48_000, SampleFormat::U8),
                (1, 44_100, SampleFormat::I16)
            ]
        );
    }
}
