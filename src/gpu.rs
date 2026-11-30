//! On laptops with two graphics chips Windows wakes the discrete NVIDIA/AMD GPU for any program that
//! draws with Direct3D or OpenGL, and its driver costs ~70 MB of RAM inside the process. A wallpaper
//! and a dock need nothing of that, so Vire asks Windows (Settings → Display → Graphics, the same
//! per-app switch you can flip by hand) to run it on the power-saving GPU.
//!
//! That is only right while the screens are driven by the power-saving GPU. When a monitor hangs off
//! the discrete GPU (e.g. the HDMI port of many gaming laptops), drawing on the integrated chip forces
//! every frame to be copied across GPUs, which stutters. In that case Vire sets "Let Windows decide".
//!
//! Vire remembers the value it wrote (HKCU\Software\Vire\GpuPreference) and only ever replaces its
//! own value; a choice the user made by hand is never overwritten.

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Devices::Display::{GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, QDC_ONLY_ACTIVE_PATHS};
use windows::Win32::Foundation::{ERROR_SUCCESS, LUID};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory6, DXGI_GPU_PREFERENCE_MINIMUM_POWER};
use windows::Win32::System::Registry::{RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ};

const PREFS: PCWSTR = w!("Software\\Microsoft\\DirectX\\UserGpuPreferences");
const OURS: PCWSTR = w!("Software\\Vire\\GpuPreference");
const POWER_SAVING: &str = "GpuPreference=1;";
const LET_WINDOWS_DECIDE: &str = "GpuPreference=0;";

/// Returns true when the preference was just changed — the caller must restart once so it applies.
pub fn ensure_power_saving() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let name = HSTRING::from(exe.as_os_str());
    let Some(on_discrete) = display_on_discrete_gpu() else { return false };
    let want = if on_discrete { LET_WINDOWS_DECIDE } else { POWER_SAVING };

    let current = read(PREFS, &name);
    let ours = read(OURS, &name);
    let managed = match (&current, &ours) {
        (None, _) => true,                                   // nothing set yet
        (Some(c), Some(o)) => c == o,                        // still the value Vire wrote
        (Some(c), None) => c == POWER_SAVING,                // written by older Vire builds
    };
    if !managed || current.as_deref() == Some(want) {
        if managed && ours.as_deref() != Some(want) { write(OURS, &name, want); }
        return false;
    }
    write(PREFS, &name, want) && { write(OURS, &name, want); true }
}

/// Some(true) when any active screen is driven by a GPU other than the power-saving one.
/// None when it can't be told (then nothing is changed).
pub fn display_on_discrete_gpu() -> Option<bool> {
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory1().ok()?;
        let low: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_MINIMUM_POWER).ok()?;
        let low = low.GetDesc1().ok()?.AdapterLuid;

        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS { return None; }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS {
            return None;
        }
        let same = |a: LUID| a.LowPart == low.LowPart && a.HighPart == low.HighPart;
        Some(paths[..np as usize].iter().any(|p| !same(p.targetInfo.adapterId)))
    }
}

fn read(key: PCWSTR, name: &HSTRING) -> Option<String> {
    unsafe {
        let mut buf = [0u16; 128];
        let mut len = (buf.len() * 2) as u32;
        if RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)) != ERROR_SUCCESS {
            return None;
        }
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_owned())
    }
}

fn write(key: PCWSTR, name: &HSTRING, value: &str) -> bool {
    let v: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key, name, REG_SZ.0, Some(v.as_ptr() as *const _), (v.len() * 2) as u32) == ERROR_SUCCESS }
}
