use windows::core::{BSTR, GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    eConsole, eRender, DigitalAudioDisplayDevice, Handset, Headphones, Headset, IAudioClient,
    IMMDevice, IMMDeviceEnumerator, LineLevel, MMDeviceEnumerator, Microphone,
    PKEY_AudioEndpoint_FormFactor, RemoteNetworkDevice, SPDIF, Speakers,
    UnknownDigitalPassthrough, UnknownFormFactor, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_UNSUPPORTED_FORMAT,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

const PKEY_DEVICE_ENUMERATOR_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 24,
};

pub struct ComScope {
    should_uninit: bool,
}

impl ComScope {
    pub fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit = hr == S_OK || hr == S_FALSE;
        let _ = hr == RPC_E_CHANGED_MODE;
        Self { should_uninit }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn format_hresult(hr: HRESULT) -> String {
    format!("0x{:08X}", hr.0 as u32)
}

pub fn friendly_error(hr: HRESULT, context: &str) -> String {
    if hr == AUDCLNT_E_DEVICE_IN_USE {
        return "Audio device is busy in exclusive mode with another application".to_string();
    }
    if hr == AUDCLNT_E_UNSUPPORTED_FORMAT {
        return "Audio device rejected the track's native sample rate / bit depth in exclusive mode"
            .to_string();
    }
    if hr == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        return "Exclusive mode is disabled for this audio device in Windows Sound settings"
            .to_string();
    }
    if hr == AUDCLNT_E_DEVICE_INVALIDATED {
        return "Audio device was disconnected".to_string();
    }
    format!("{context} ({})", format_hresult(hr))
}

#[derive(Clone, Debug, Default)]
pub struct OutputDeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enumerator: String,
    pub is_default: bool,
    pub is_external: bool,
    pub is_bluetooth: bool,
    pub default_sample_rate_hz: u32,
    pub default_channels: u32,
    pub default_bit_depth: u32,
}

fn form_factor_name(form_factor: u32) -> &'static str {
    if form_factor == RemoteNetworkDevice.0 as u32 {
        "network"
    } else if form_factor == Speakers.0 as u32 {
        "speakers"
    } else if form_factor == LineLevel.0 as u32 {
        "line"
    } else if form_factor == Headphones.0 as u32 {
        "headphones"
    } else if form_factor == Microphone.0 as u32 {
        "microphone"
    } else if form_factor == Headset.0 as u32 {
        "headset"
    } else if form_factor == Handset.0 as u32 {
        "handset"
    } else if form_factor == UnknownDigitalPassthrough.0 as u32 {
        "digital"
    } else if form_factor == SPDIF.0 as u32 {
        "spdif"
    } else if form_factor == DigitalAudioDisplayDevice.0 as u32 {
        "hdmi"
    } else {
        "unknown"
    }
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_ascii_lowercase().contains(&needle.to_ascii_lowercase())
}

fn starts_with_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .starts_with(&prefix.to_ascii_lowercase())
}

pub fn is_bluetooth_device(name: &str, enumerator: &str) -> bool {
    starts_with_ci(enumerator, "BTH")
        || contains_ci(enumerator, "Bluetooth")
        || contains_ci(name, "Bluetooth")
        || contains_ci(name, "Hands-Free AG")
}

pub fn classify_external(name: &str, enumerator: &str, form_factor: u32) -> bool {
    if is_bluetooth_device(name, enumerator) {
        return false;
    }
    if contains_ci(enumerator, "USB") {
        return true;
    }
    if form_factor == SPDIF.0 as u32
        || form_factor == UnknownDigitalPassthrough.0 as u32
        || form_factor == DigitalAudioDisplayDevice.0 as u32
        || form_factor == LineLevel.0 as u32
    {
        return true;
    }
    const EXTERNAL_KEYWORDS: &[&str] = &[
        "dac",
        "usb",
        "external",
        "spdif",
        "optical",
        "coaxial",
        "hdmi",
        "displayport",
        "topping",
        "ifi",
        "fiio",
        "jadeaudio",
        "focusrite",
        "schiit",
        "smsl",
        "moondrop",
        "shanling",
        "hiby",
        "ibasso",
        "chord",
        "qudelix",
        "apple usb-c",
    ];
    if EXTERNAL_KEYWORDS.iter().any(|kw| contains_ci(name, kw)) {
        return true;
    }
    if form_factor == Headphones.0 as u32 && !contains_ci(enumerator, "HDAUDIO") {
        return true;
    }
    false
}

fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let s = unsafe { pwstr.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
    s
}

fn read_prop_string(props: &IPropertyStore, key: &PROPERTYKEY) -> String {
    match unsafe { props.GetValue(key) } {
        Ok(pv) => BSTR::try_from(&pv)
            .map(|b| b.to_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

fn read_prop_u32(props: &IPropertyStore, key: &PROPERTYKEY) -> Option<u32> {
    let pv = unsafe { props.GetValue(key) }.ok()?;
    u32::try_from(&pv)
        .ok()
        .or_else(|| i32::try_from(&pv).ok().map(|v| v as u32))
}

pub fn read_device_id_and_name(device: &IMMDevice) -> (String, String) {
    let id = unsafe { device.GetId() }
        .map(pwstr_to_string_and_free)
        .unwrap_or_default();
    let name = unsafe { device.OpenPropertyStore(STGM_READ) }
        .ok()
        .map(|props| read_prop_string(&props, &PKEY_DEVICE_FRIENDLY_NAME))
        .unwrap_or_default();
    let display = if name.is_empty() { id.clone() } else { name };
    (id, display)
}

pub fn open_output_device(requested_id: &str) -> Result<IMMDevice, String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| friendly_error(e.code(), "Failed to create audio device enumerator"))?;

    let device = if !requested_id.is_empty() {
        let wide: Vec<u16> = requested_id
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { enumerator.GetDevice(PCWSTR::from_raw(wide.as_ptr())) }
    } else {
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
    };

    device.map_err(|e| friendly_error(e.code(), "Could not open selected output device"))
}

pub fn enumerate_output_devices() -> Vec<OutputDeviceInfo> {
    let _com = ComScope::init();
    let mut out = Vec::new();

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(_) => return out,
        };

    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|dev| unsafe { dev.GetId() }.ok())
        .map(pwstr_to_string_and_free)
        .unwrap_or_default();

    let collection = match unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) } {
        Ok(c) => c,
        Err(_) => return out,
    };

    let count = match unsafe { collection.GetCount() } {
        Ok(n) => n,
        Err(_) => return out,
    };

    for i in 0..count {
        let dev = match unsafe { collection.Item(i) } {
            Ok(d) => d,
            Err(_) => continue,
        };

        let id = unsafe { dev.GetId() }
            .map(pwstr_to_string_and_free)
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }

        let mut info = OutputDeviceInfo {
            is_default: id == default_id,
            id,
            ..Default::default()
        };

        let mut form_factor = UnknownFormFactor.0 as u32;
        if let Ok(props) = unsafe { dev.OpenPropertyStore(STGM_READ) } {
            info.name = read_prop_string(&props, &PKEY_DEVICE_FRIENDLY_NAME);
            if let Some(ff) = read_prop_u32(&props, &PKEY_AudioEndpoint_FormFactor) {
                form_factor = ff;
            }
            info.enumerator = read_prop_string(&props, &PKEY_DEVICE_ENUMERATOR_NAME);
        }

        if info.name.is_empty() {
            info.name = info.id.clone();
        }
        info.kind = form_factor_name(form_factor).to_string();
        info.is_bluetooth = is_bluetooth_device(&info.name, &info.enumerator);
        info.is_external =
            !info.is_bluetooth && classify_external(&info.name, &info.enumerator, form_factor);

        if let Ok(client) = unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            if let Ok(mix_ptr) = unsafe { client.GetMixFormat() } {
                if !mix_ptr.is_null() {
                    let mix: &WAVEFORMATEX = unsafe { &*mix_ptr };
                    info.default_sample_rate_hz = mix.nSamplesPerSec;
                    info.default_channels = mix.nChannels as u32;
                    if mix.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE && mix.cbSize >= 22 {
                        let ext: &WAVEFORMATEXTENSIBLE =
                            unsafe { &*(mix_ptr as *const WAVEFORMATEXTENSIBLE) };
                        let valid = unsafe { ext.Samples.wValidBitsPerSample };
                        info.default_bit_depth = if valid > 0 {
                            valid as u32
                        } else {
                            mix.wBitsPerSample as u32
                        };
                    } else {
                        info.default_bit_depth = mix.wBitsPerSample as u32;
                    }
                    unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
                }
            }
        }

        out.push(info);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_jadeaudio_usb_dac_as_external() {
        assert!(classify_external(
            "Headphones (JadeAudio JA11)",
            "USB",
            Headphones.0 as u32
        ));
        assert!(!classify_external(
            "Speakers (Realtek(R) Audio)",
            "HDAUDIO",
            Speakers.0 as u32
        ));
        assert!(!classify_external(
            "Headphones (Sony WH-1000XM5)",
            "BTHENUM",
            Headphones.0 as u32
        ));
    }
}
