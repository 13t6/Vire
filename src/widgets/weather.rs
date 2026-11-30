//! Weather widget: current weather conditions and 3-day forecast powered by Open-Meteo.
//! Fetches weather data and geocoding via WinHTTP on background threads with caching.
//! Draws a smoked-glass card with pure raster-primitive weather icons.

use super::*;
use crate::raster::{draw_mask, fill_rrect, glow_disc, line_aa, rgba, stroke_rrect, text_mask_ex, R};
use eframe::egui::Ui;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
};

pub const INFO: KindInfo = KindInfo {
    id: "weather",
    name: "Thời tiết",
    desc: "Thời tiết hiện tại và dự báo 3 ngày tới từ Open-Meteo.",
    category: Category::Productivity,
    default_size: (300, 170),
    min_size: (220, 120),
    defaults: || {
        json!({
            "city": "Hà Nội",
            "lat": 21.0285,
            "lon": 105.8542,
            "fahrenheit": false,
            "opacity": 1.0,
            "blur": true
        })
    },
    create: || Box::new(WeatherWidget),
    customize,
};

struct WeatherWidget;

#[derive(Clone, Debug)]
pub struct CurrentWeather {
    pub temp: f32,
    pub apparent_temp: f32,
    pub weather_code: u32,
    pub wind_speed: f32,
    pub is_day: bool,
}

#[derive(Clone, Debug)]
pub struct DayForecast {
    pub date: String,
    pub weather_code: u32,
    pub temp_max: f32,
    pub temp_min: f32,
}

#[derive(Clone, Debug)]
pub struct WeatherData {
    pub current: CurrentWeather,
    pub daily: Vec<DayForecast>,
}

struct CacheEntry {
    data: Option<WeatherData>,
    last_attempt: Instant,
    last_success: Option<Instant>,
    fetching: bool,
    error: Option<String>,
    error_count: u32,
}

type CacheKey = (i32, i32);

fn cache_key(lat: f64, lon: f64) -> CacheKey {
    ((lat * 100.0).round() as i32, (lon * 100.0).round() as i32)
}

static WEATHER_CACHE: Mutex<Option<HashMap<CacheKey, CacheEntry>>> = Mutex::new(None);

pub fn should_fetch(
    now: Instant,
    last_attempt: Instant,
    last_success: Option<Instant>,
    error_count: u32,
) -> bool {
    if error_count > 0 {
        // While offline: retry every 2 minutes; switch to 5 minutes only after repeated failures (>= 3).
        let cooldown = if error_count >= 3 {
            Duration::from_secs(5 * 60)
        } else {
            Duration::from_secs(2 * 60)
        };
        now.checked_duration_since(last_attempt).unwrap_or_default() >= cooldown
    } else if let Some(succ) = last_success {
        // Normal refresh: every 30 minutes after last successful fetch.
        now.checked_duration_since(succ).unwrap_or_default() >= Duration::from_secs(30 * 60)
    } else {
        // Initial fetch before any success or error
        true
    }
}

fn get_cached(lat: f64, lon: f64) -> (Option<WeatherData>, bool, Option<String>) {
    let mut lock = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = lock.get_or_insert_with(HashMap::new);
    let k = cache_key(lat, lon);
    if let Some(entry) = map.get(&k) {
        (entry.data.clone(), entry.fetching, entry.error.clone())
    } else {
        (None, false, None)
    }
}

struct FetchGuard {
    key: CacheKey,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        let mut lock = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = lock.as_mut() {
            if let Some(entry) = map.get_mut(&self.key) {
                if entry.fetching {
                    entry.fetching = false;
                    if entry.error.is_none() && entry.data.is_none() {
                        entry.error = Some("Lỗi kết nối mạng".to_string());
                        entry.error_count = entry.error_count.saturating_add(1);
                    }
                }
            }
        }
    }
}

fn fetch_weather_async(lat: f64, lon: f64) {
    let now = Instant::now();
    let k = cache_key(lat, lon);
    {
        let mut lock = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = lock.get_or_insert_with(HashMap::new);

        // Do not spawn a second thread while any fetch is in progress
        if map.values().any(|e| e.fetching) {
            return;
        }

        let entry = map.entry(k).or_insert_with(|| CacheEntry {
            data: None,
            last_attempt: now.checked_sub(Duration::from_secs(3600)).unwrap_or(now),
            last_success: None,
            fetching: false,
            error: None,
            error_count: 0,
        });

        if !should_fetch(now, entry.last_attempt, entry.last_success, entry.error_count) {
            return;
        }

        entry.fetching = true;
        entry.last_attempt = now;
    }

    std::thread::spawn(move || {
        let _guard = FetchGuard { key: k };

        let host = "api.open-meteo.com";
        let path = format!(
            "/v1/forecast?latitude={:.4}&longitude={:.4}&current=temperature_2m,apparent_temperature,weather_code,wind_speed_10m,is_day&daily=temperature_2m_max,temperature_2m_min,weather_code&timezone=auto&forecast_days=4",
            lat, lon
        );

        let res = winhttp_get(host, &path).and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes)
                .map_err(|e| e.to_string())
                .and_then(|json| {
                    parse_weather_response(&json).ok_or_else(|| "Không thể phân tích dữ liệu thời tiết".to_string())
                })
        });

        let mut lock = WEATHER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = lock.get_or_insert_with(HashMap::new);
        if let Some(entry) = map.get_mut(&k) {
            entry.fetching = false;
            match res {
                Ok(data) => {
                    entry.data = Some(data);
                    entry.last_success = Some(Instant::now());
                    entry.error = None;
                    entry.error_count = 0;
                }
                Err(err) => {
                    entry.error = Some(err);
                    entry.error_count = entry.error_count.saturating_add(1);
                }
            }
        }
    });
}

// ------------------------------------------------------------------ WinHTTP & Geocoding

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn winhttp_get(host: &str, path_and_query: &str) -> Result<Vec<u8>, String> {
    unsafe {
        let session = WinHttpOpen(
            w!("Vire/1.0"),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let session = WinHttpHandle(session);

        let _ = WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 5000);

        let host_w = HSTRING::from(host);
        let connect = WinHttpConnect(session.0, &host_w, INTERNET_DEFAULT_HTTPS_PORT, 0);
        if connect.is_null() {
            return Err("WinHttpConnect failed".into());
        }
        let connect = WinHttpHandle(connect);

        let path_w = HSTRING::from(path_and_query);
        let request = WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            &path_w,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }
        let request = WinHttpHandle(request);

        let _ = WinHttpSetTimeouts(request.0, 5000, 5000, 5000, 5000);

        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .map_err(|e| format!("WinHttpSendRequest error: {e}"))?;

        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("WinHttpReceiveResponse error: {e}"))?;

        let mut body = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let mut bytes_read = 0u32;
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut bytes_read,
            )
            .map_err(|e| format!("WinHttpReadData error: {e}"))?;

            if bytes_read == 0 {
                break;
            }
            body.extend_from_slice(&buf[..bytes_read as usize]);
        }

        Ok(body)
    }
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{:02X}", b);
            }
        }
    }
    out
}

pub fn parse_weather_response(json: &Value) -> Option<WeatherData> {
    let cur = json.get("current")?;
    let temp = cur.get("temperature_2m")?.as_f64()? as f32;
    let apparent_temp = cur.get("apparent_temperature").and_then(|v| v.as_f64()).unwrap_or(temp as f64) as f32;
    let weather_code = cur.get("weather_code")?.as_u64()? as u32;
    let wind_speed = cur.get("wind_speed_10m").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
    let is_day = cur.get("is_day").and_then(|v| v.as_u64()).map(|d| d == 1).unwrap_or(true);

    let current = CurrentWeather {
        temp,
        apparent_temp,
        weather_code,
        wind_speed,
        is_day,
    };

    let mut daily = Vec::new();
    if let Some(d) = json.get("daily") {
        let times = d.get("time").and_then(|v| v.as_array());
        let codes = d.get("weather_code").and_then(|v| v.as_array());
        let maxs = d.get("temperature_2m_max").and_then(|v| v.as_array());
        let mins = d.get("temperature_2m_min").and_then(|v| v.as_array());

        if let (Some(times), Some(codes), Some(maxs), Some(mins)) = (times, codes, maxs, mins) {
            let n = times.len().min(codes.len()).min(maxs.len()).min(mins.len());
            // Index 0 is today, indices 1..4 are next days
            for i in 1..n {
                let date = times[i].as_str().unwrap_or("").to_string();
                let weather_code = codes[i].as_u64().unwrap_or(0) as u32;
                let temp_max = maxs[i].as_f64().unwrap_or(0.0) as f32;
                let temp_min = mins[i].as_f64().unwrap_or(0.0) as f32;
                daily.push(DayForecast {
                    date,
                    weather_code,
                    temp_max,
                    temp_min,
                });
            }
        }
    }

    Some(WeatherData { current, daily })
}

pub fn wmo_desc(code: u32) -> &'static str {
    match code {
        0 => "Trời quang",
        1 => "Ít mây",
        2 => "Mây rải rác",
        3 => "Nhiều mây",
        45 | 48 => "Sương mù",
        51 | 53 | 55 => "Mưa phùn",
        56 | 57 => "Mưa phùn băng",
        61 => "Mưa nhỏ",
        63 => "Mưa vừa",
        65 => "Mưa to",
        66 | 67 => "Mưa băng",
        71 | 73 | 75 | 77 => "Tuyết rơi",
        80 | 81 | 82 => "Mưa rào",
        85 | 86 => "Mưa tuyết",
        95 => "Dông sét",
        96 | 99 => "Dông mưa đá",
        _ => "Thời tiết",
    }
}

fn format_temp(celsius: f32, fahrenheit: bool) -> String {
    if fahrenheit {
        format!("{:.0}°", celsius * 1.8 + 32.0)
    } else {
        format!("{:.0}°", celsius)
    }
}

fn civil_to_days(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) as i64 + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn weekday_short(y: i32, m: u32, d: u32, vi: bool) -> &'static str {
    let days = civil_to_days(y, m, d);
    let idx = (days + 3).rem_euclid(7) as usize;
    if vi {
        const VI_DAYS: [&str; 7] = ["T2", "T3", "T4", "T5", "T6", "T7", "CN"];
        VI_DAYS[idx % 7]
    } else {
        const EN_DAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
        EN_DAYS[idx % 7]
    }
}

fn parse_ymd(s: &str) -> Option<(i32, u32, u32)> {
    let mut parts = s.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    Some((y, m, d))
}

// ------------------------------------------------------------------ Raster Icon Painting

fn draw_weather_icon(c: &mut Canvas, code: u32, is_day: bool, cx: f32, cy: f32, r: f32, op: f32, s: f32) {
    match code {
        0 => {
            if is_day {
                // Sun
                glow_disc(c, cx, cy, r * 1.3, r * 1.3, rgba(255, 180, 40, 0.45 * op), 0.6);
                fill_rrect(c, R { x: cx - r * 0.52, y: cy - r * 0.52, w: r * 1.04, h: r * 1.04 }, r * 0.52, |_| rgba(255, 205, 50, 0.98 * op));
                let line_w = (1.8 * s).max(1.0);
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::PI / 4.0;
                    let (cos, sin) = (a.cos(), a.sin());
                    let p0 = (cx + cos * r * 0.72, cy + sin * r * 0.72);
                    let p1 = (cx + cos * r * 1.02, cy + sin * r * 1.02);
                    line_aa(c, p0, p1, line_w, rgba(255, 215, 60, 0.9 * op));
                }
            } else {
                // Moon
                glow_disc(c, cx, cy, r * 1.2, r * 1.2, rgba(160, 190, 255, 0.35 * op), 0.5);
                fill_rrect(c, R { x: cx - r * 0.65, y: cy - r * 0.65, w: r * 1.3, h: r * 1.3 }, r * 0.65, |_| rgba(230, 240, 255, 0.95 * op));
                fill_rrect(c, R { x: cx - r * 0.22, y: cy - r * 0.82, w: r * 1.1, h: r * 1.1 }, r * 0.55, |_| rgba(16, 18, 28, 0.95 * op));
            }
        }
        1 | 2 => {
            // Partly cloudy: sun / moon behind cloud
            if is_day {
                let sx = cx - r * 0.35;
                let sy = cy - r * 0.35;
                let sr = r * 0.45;
                glow_disc(c, sx, sy, sr * 1.3, sr * 1.3, rgba(255, 180, 40, 0.35 * op), 0.5);
                fill_rrect(c, R { x: sx - sr * 0.5, y: sy - sr * 0.5, w: sr, h: sr }, sr * 0.5, |_| rgba(255, 205, 50, 0.95 * op));
                let line_w = (1.5 * s).max(1.0);
                for i in [3, 4, 5, 6] {
                    let a = i as f32 * std::f32::consts::PI / 4.0;
                    let (cos, sin) = (a.cos(), a.sin());
                    let p0 = (sx + cos * sr * 0.7, sy + sin * sr * 0.7);
                    let p1 = (sx + cos * sr * 1.1, sy + sin * sr * 1.1);
                    line_aa(c, p0, p1, line_w, rgba(255, 215, 60, 0.85 * op));
                }
            } else {
                let mx = cx - r * 0.35;
                let my = cy - r * 0.35;
                let mr = r * 0.45;
                fill_rrect(c, R { x: mx - mr * 0.6, y: my - mr * 0.6, w: mr * 1.2, h: mr * 1.2 }, mr * 0.6, |_| rgba(230, 240, 255, 0.95 * op));
                fill_rrect(c, R { x: mx - mr * 0.2, y: my - mr * 0.75, w: mr, h: mr }, mr * 0.5, |_| rgba(16, 18, 28, 0.95 * op));
            }
            fill_rrect(c, R { x: cx - r * 0.55, y: cy + r * 0.05, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(215, 228, 245, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.22, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(230, 238, 252, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.38, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(245, 248, 255, 0.98 * op));
        }
        3 => {
            // Overcast
            fill_rrect(c, R { x: cx - r * 0.65, y: cy - r * 0.25, w: r * 1.0, h: r * 0.45 }, r * 0.22, |_| rgba(170, 185, 205, 0.8 * op));
            fill_rrect(c, R { x: cx - r * 0.35, y: cy - r * 0.45, w: r * 0.65, h: r * 0.65 }, r * 0.32, |_| rgba(185, 198, 218, 0.85 * op));
            fill_rrect(c, R { x: cx - r * 0.55, y: cy + r * 0.05, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(215, 228, 245, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.20, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(230, 238, 252, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.35, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(242, 246, 255, 0.98 * op));
        }
        45 | 48 => {
            // Fog
            fill_rrect(c, R { x: cx - r * 0.5, y: cy - r * 0.25, w: r * 1.0, h: r * 0.42 }, r * 0.21, |_| rgba(200, 215, 230, 0.9 * op));
            fill_rrect(c, R { x: cx - r * 0.1, y: cy - r * 0.45, w: r * 0.55, h: r * 0.55 }, r * 0.27, |_| rgba(220, 230, 245, 0.95 * op));
            let line_w = (1.8 * s).max(1.0);
            line_aa(c, (cx - r * 0.6, cy + r * 0.28), (cx + r * 0.6, cy + r * 0.28), line_w, rgba(195, 210, 228, 0.8 * op));
            line_aa(c, (cx - r * 0.45, cy + r * 0.48), (cx + r * 0.45, cy + r * 0.48), line_w, rgba(180, 200, 222, 0.7 * op));
            line_aa(c, (cx - r * 0.55, cy + r * 0.68), (cx + r * 0.55, cy + r * 0.68), line_w, rgba(165, 190, 216, 0.6 * op));
        }
        51..=67 | 80..=82 => {
            // Rain / Drizzle
            fill_rrect(c, R { x: cx - r * 0.55, y: cy - r * 0.12, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(185, 205, 225, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.35, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(205, 220, 238, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.50, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(225, 235, 248, 0.98 * op));
            let len = if code >= 63 || code == 81 || code == 82 { r * 0.38 } else { r * 0.26 };
            let drops = [(-0.35, 0.38), (-0.08, 0.42), (0.18, 0.38), (0.42, 0.42)];
            let line_w = (1.6 * s).max(1.0);
            for &(dx, dy) in &drops {
                let p0 = (cx + dx * r, cy + dy * r);
                let p1 = (cx + dx * r - r * 0.09, cy + dy * r + len);
                line_aa(c, p0, p1, line_w, rgba(90, 170, 255, 0.95 * op));
            }
        }
        71..=77 | 85..=86 => {
            // Snow
            fill_rrect(c, R { x: cx - r * 0.55, y: cy - r * 0.12, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(200, 215, 235, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.35, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(220, 230, 245, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.50, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(240, 245, 255, 0.98 * op));
            let flakes = [(-0.32, 0.42), (-0.05, 0.52), (0.25, 0.42)];
            let sw = (3.2 * s).max(2.0);
            for &(dx, dy) in &flakes {
                fill_rrect(c, R { x: cx + dx * r - sw / 2.0, y: cy + dy * r - sw / 2.0, w: sw, h: sw }, sw / 2.0, |_| rgba(240, 248, 255, 0.98 * op));
            }
        }
        95..=99 => {
            // Thunderstorm
            fill_rrect(c, R { x: cx - r * 0.55, y: cy - r * 0.15, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(120, 135, 160, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.38, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(140, 155, 180, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.52, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(160, 175, 200, 0.98 * op));
            let p0 = (cx + r * 0.02, cy + r * 0.05);
            let p1 = (cx - r * 0.15, cy + r * 0.36);
            let p2 = (cx + r * 0.06, cy + r * 0.33);
            let p3 = (cx - r * 0.12, cy + r * 0.68);
            let lw = (2.2 * s).max(1.4);
            line_aa(c, p0, p1, lw, rgba(255, 230, 75, 0.98 * op));
            line_aa(c, p1, p2, lw, rgba(255, 230, 75, 0.98 * op));
            line_aa(c, p2, p3, lw, rgba(255, 230, 75, 0.98 * op));
        }
        _ => {
            fill_rrect(c, R { x: cx - r * 0.55, y: cy + r * 0.05, w: r * 1.15, h: r * 0.48 }, r * 0.24, |_| rgba(215, 228, 245, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.45, y: cy - r * 0.20, w: r * 0.6, h: r * 0.6 }, r * 0.3, |_| rgba(230, 238, 252, 0.95 * op));
            fill_rrect(c, R { x: cx - r * 0.05, y: cy - r * 0.35, w: r * 0.7, h: r * 0.7 }, r * 0.35, |_| rgba(242, 246, 255, 0.98 * op));
        }
    }
}

// ------------------------------------------------------------------ Widget Implementation

impl Widget for WeatherWidget {
    fn render(&mut self, ctx: &Ctx, cfg: &Value, c: &mut Canvas) -> bool {
        let op = cfg.get("opacity").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
        let s = ctx.scale;
        let (w, h) = (c.w as f32, c.h as f32);
        let card = R { x: 4.0 * s, y: 4.0 * s, w: w - 8.0 * s, h: h - 8.0 * s };
        let rad = 22.0 * s;

        // Smoked glass: dark tint, top sheen, thin light rim
        fill_rrect(c, card, rad, |fy| rgba(16, 18, 28, (0.66 - 0.10 * fy) * op));
        fill_rrect(c, R { h: card.h * 0.45, ..card }, rad, |fy| rgba(255, 255, 255, 0.07 * (1.0 - fy) * op));
        stroke_rrect(c, card, rad, 1.2 * s, |fy| rgba(255, 255, 255, (0.40 - 0.24 * fy) * op));

        let city = cfg.get("city").and_then(|v| v.as_str()).unwrap_or("Hà Nội");
        let lat = cfg.get("lat").and_then(|v| v.as_f64()).unwrap_or(21.0285);
        let lon = cfg.get("lon").and_then(|v| v.as_f64()).unwrap_or(105.8542);
        let fahrenheit = cfg.get("fahrenheit").and_then(|v| v.as_bool()).unwrap_or(false);

        fetch_weather_async(lat, lon);
        let (cached_data, _fetching, error) = get_cached(lat, lon);

        let pad = 16.0 * s;

        if let Some(data) = cached_data {
            let top_y = card.y + pad * 0.75;
            let top_h = (card.h - 2.0 * pad) * 0.58;
            let bottom_y = top_y + top_h + 4.0 * s;
            let bottom_h = (card.y + card.h - pad * 0.75 - bottom_y).max(10.0);

            // 1. City Name
            let city_px = (13.0 * s).clamp(11.0, 16.0 * s) as i32;
            let city_m = text_mask_ex(city, city_px, 600, "Segoe UI", 0);
            draw_mask(c, &city_m, card.x + pad, top_y, rgba(255, 255, 255, 0.85 * op));

            if error.is_some() {
                let err_px = (10.0 * s).clamp(9.0, 12.0 * s) as i32;
                let err_m = text_mask_ex("· Không có mạng", err_px, 400, "Segoe UI", 0);
                draw_mask(c, &err_m, card.x + pad + city_m.w as f32 + 6.0 * s, top_y + 1.0 * s, rgba(255, 180, 100, 0.75 * op));
            }

            // 2. Big Temperature
            let temp_str = format_temp(data.current.temp, fahrenheit);
            let temp_px = (top_h * 0.54).clamp(24.0, 42.0 * s) as i32;
            let temp_m = text_mask_ex(&temp_str, temp_px, 700, "Segoe UI", 0);
            let temp_y = top_y + city_m.h as f32 + 2.0 * s;
            draw_mask(c, &temp_m, card.x + pad, temp_y, rgba(255, 255, 255, 0.98 * op));

            // 3. Condition text & feels-like/wind
            let cond_text = wmo_desc(data.current.weather_code);
            let cond_px = (12.5 * s).clamp(10.0, 15.0 * s) as i32;
            let cond_m = text_mask_ex(cond_text, cond_px, 600, "Segoe UI", 0);
            let cond_x = card.x + pad + temp_m.w as f32 + 8.0 * s;
            let cond_y = temp_y + (temp_m.h as f32 - cond_m.h as f32) / 2.0 - 5.0 * s;
            draw_mask(c, &cond_m, cond_x, cond_y, rgba(255, 255, 255, 0.90 * op));

            let fl_str = format_temp(data.current.apparent_temp, fahrenheit);
            let sub_str = format!("Cảm giác {fl_str} · Gió {:.0} km/h", data.current.wind_speed);
            let sub_px = (10.5 * s).clamp(9.0, 13.0 * s) as i32;
            let sub_m = text_mask_ex(&sub_str, sub_px, 400, "Segoe UI", 0);
            let sub_y = cond_y + cond_m.h as f32 + 3.0 * s;
            draw_mask(c, &sub_m, cond_x, sub_y, rgba(255, 255, 255, 0.65 * op));

            // 4. Large Icon on top-right
            let icon_r = (top_h * 0.38).clamp(14.0 * s, 22.0 * s);
            let icon_cx = card.x + card.w - pad - icon_r - 2.0 * s;
            let icon_cy = top_y + top_h * 0.44;
            draw_weather_icon(c, data.current.weather_code, data.current.is_day, icon_cx, icon_cy, icon_r, op, s);

            // 5. 3 Next-day cards
            let days_count = data.daily.len().min(3);
            if days_count > 0 {
                let gw = card.w - 2.0 * pad;
                let gap = 6.0 * s;
                let col_w = (gw - 2.0 * gap) / 3.0;
                let vi = ui_vietnamese();

                for i in 0..days_count {
                    let day = &data.daily[i];
                    let col_x = card.x + pad + i as f32 * (col_w + gap);
                    let col_r = R { x: col_x, y: bottom_y, w: col_w, h: bottom_h };

                    fill_rrect(c, col_r, 10.0 * s, |_| rgba(255, 255, 255, 0.05 * op));
                    stroke_rrect(c, col_r, 10.0 * s, 1.0 * s, |_| rgba(255, 255, 255, 0.12 * op));

                    let weekday = if let Some((y, m, d)) = parse_ymd(&day.date) {
                        weekday_short(y, m, d, vi)
                    } else {
                        "..."
                    };
                    let day_px = (11.0 * s).clamp(9.0, 13.0 * s) as i32;
                    let day_m = text_mask_ex(weekday, day_px, 600, "Segoe UI", 0);
                    let day_y = col_r.y + 4.0 * s;
                    draw_mask(c, &day_m, col_r.cx() - day_m.w as f32 / 2.0, day_y, rgba(255, 255, 255, 0.85 * op));

                    let mini_r = (bottom_h * 0.18).clamp(6.0 * s, 9.0 * s);
                    let mini_cy = col_r.y + bottom_h * 0.52;
                    draw_weather_icon(c, day.weather_code, true, col_r.cx(), mini_cy, mini_r, op, s);

                    let max_t = format_temp(day.temp_max, fahrenheit);
                    let min_t = format_temp(day.temp_min, fahrenheit);
                    let temp_range = format!("{max_t} {min_t}");
                    let tr_px = (10.0 * s).clamp(8.5, 12.0 * s) as i32;
                    let tr_m = text_mask_ex(&temp_range, tr_px, 600, "Segoe UI", 0);
                    let tr_y = col_r.y + col_r.h - tr_m.h as f32 - 4.0 * s;
                    draw_mask(c, &tr_m, col_r.cx() - tr_m.w as f32 / 2.0, tr_y, rgba(255, 255, 255, 0.80 * op));
                }
            }
        } else {
            // Loading or Error state with no cached data
            let city_px = (15.0 * s).clamp(12.0, 18.0 * s) as i32;
            let city_m = text_mask_ex(city, city_px, 600, "Segoe UI", 0);
            draw_mask(c, &city_m, card.x + pad, card.y + pad, rgba(255, 255, 255, 0.95 * op));

            let msg = if error.is_some() { "Không có mạng" } else { "Đang tải…" };
            let msg_px = (16.0 * s).clamp(13.0, 20.0 * s) as i32;
            let msg_m = text_mask_ex(msg, msg_px, 500, "Segoe UI", 0);
            draw_mask(
                c,
                &msg_m,
                card.cx() - msg_m.w as f32 / 2.0,
                card.cy() - msg_m.h as f32 / 2.0,
                rgba(255, 255, 255, 0.70 * op),
            );
        }

        true
    }

    fn interval_ms(&self, cfg: &Value, _now: &Now, _audio: bool) -> u32 {
        let lat = cfg.get("lat").and_then(|v| v.as_f64()).unwrap_or(21.0285);
        let lon = cfg.get("lon").and_then(|v| v.as_f64()).unwrap_or(105.8542);
        let (data, fetching, error) = get_cached(lat, lon);
        if fetching || data.is_none() || error.is_some() {
            3_000
        } else {
            60_000
        }
    }

    fn blur_radius(&self, cfg: &Value) -> Option<f32> {
        cfg.get("blur").and_then(|v| v.as_bool()).unwrap_or(true).then_some(22.0)
    }
}

// ------------------------------------------------------------------ Customize UI

#[derive(Clone)]
struct GeoResult {
    name: String,
    lat: f64,
    lon: f64,
}

enum GeoState {
    Idle,
    Searching(String),
    Success(GeoResult),
    NotFound(String),
    Error(String),
}

static GEO_STATE: Mutex<Option<(String, GeoState)>> = Mutex::new(None);
static CITY_INPUT: Mutex<Option<String>> = Mutex::new(None);

fn customize(ui: &mut Ui, v: &mut Value) -> bool {
    let mut changed = false;

    // 1. City search
    let cur_city = v.get("city").and_then(|x| x.as_str()).unwrap_or("Hà Nội").to_string();
    let mut city_input = {
        let mut ci = CITY_INPUT.lock().unwrap_or_else(|e| e.into_inner());
        if ci.is_none() {
            *ci = Some(cur_city);
        }
        ci.as_ref().unwrap().clone()
    };

    ui.horizontal(|ui| {
        ui.label("Thành phố:");
        let edit = ui.text_edit_singleline(&mut city_input);
        if edit.changed() {
            *CITY_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(city_input.clone());
        }
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(eframe::egui::Key::Enter));
        let btn = ui.button("Tìm").clicked();
        if (btn || enter) && !city_input.trim().is_empty() {
            let query = city_input.trim().to_string();
            let mut gs = GEO_STATE.lock().unwrap_or_else(|e| e.into_inner());
            *gs = Some((query.clone(), GeoState::Searching(query.clone())));
            std::thread::spawn(move || {
                let enc = url_encode(&query);
                let host = "geocoding-api.open-meteo.com";
                let path = format!("/v1/search?name={}&count=1&language=vi", enc);
                let res = winhttp_get(host, &path).and_then(|bytes| {
                    serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string())
                });

                let mut gs = GEO_STATE.lock().unwrap_or_else(|e| e.into_inner());
                match res {
                    Ok(json) => {
                        if let Some(first) = json.get("results").and_then(|r| r.as_array()).and_then(|a| a.first()) {
                            let name = first.get("name").and_then(|n| n.as_str()).unwrap_or(&query).to_string();
                            let lat = first.get("latitude").and_then(|l| l.as_f64()).unwrap_or(0.0);
                            let lon = first.get("longitude").and_then(|l| l.as_f64()).unwrap_or(0.0);
                            *gs = Some((query, GeoState::Success(GeoResult { name, lat, lon })));
                        } else {
                            *gs = Some((query, GeoState::NotFound("Không tìm thấy kết quả".into())));
                        }
                    }
                    Err(err) => {
                        *gs = Some((query, GeoState::Error(err)));
                    }
                }
            });
        }
    });

    let cur_state = {
        let mut gs = GEO_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, GeoState::Success(ref res))) = *gs {
            v["city"] = json!(res.name);
            v["lat"] = json!(res.lat);
            v["lon"] = json!(res.lon);
            changed = true;
            let res_clone = res.clone();
            *CITY_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(res.name.clone());
            *gs = Some((res_clone.name.clone(), GeoState::Idle));
            Some(GeoState::Success(res_clone))
        } else {
            gs.as_ref().map(|(_, s)| match s {
                GeoState::Searching(q) => GeoState::Searching(q.clone()),
                GeoState::NotFound(m) => GeoState::NotFound(m.clone()),
                GeoState::Error(e) => GeoState::Error(e.clone()),
                _ => GeoState::Idle,
            })
        }
    };

    if let Some(st) = cur_state {
        match st {
            GeoState::Searching(_) => {
                ui.label("Đang tìm…");
                ui.ctx().request_repaint();
            }
            GeoState::Success(r) => {
                ui.colored_label(
                    eframe::egui::Color32::from_rgb(100, 220, 120),
                    format!("Đã chọn: {} ({:.2}, {:.2})", r.name, r.lat, r.lon),
                );
            }
            GeoState::NotFound(_) => {
                ui.colored_label(
                    eframe::egui::Color32::from_rgb(255, 180, 80),
                    "Không tìm thấy địa điểm",
                );
            }
            GeoState::Error(_) => {
                ui.colored_label(
                    eframe::egui::Color32::from_rgb(255, 100, 100),
                    "Lỗi kết nối khi tìm",
                );
            }
            _ => {}
        }
    }

    // 2. Unit options
    let mut fahr = v.get("fahrenheit").and_then(|x| x.as_bool()).unwrap_or(false);
    if ui.checkbox(&mut fahr, "Đơn vị nhiệt độ Fahrenheit (°F)").changed() {
        v["fahrenheit"] = json!(fahr);
        changed = true;
    }

    // 3. Blur option
    let mut blur = v.get("blur").and_then(|x| x.as_bool()).unwrap_or(true);
    if ui.checkbox(&mut blur, "Nền kính mờ").changed() {
        v["blur"] = json!(blur);
        changed = true;
    }

    // 4. Opacity option
    let mut op = v.get("opacity").and_then(|x| x.as_f64()).unwrap_or(1.0) as f32;
    if ui.add(eframe::egui::Slider::new(&mut op, 0.3..=1.0).text("Độ đậm")).changed() {
        v["opacity"] = json!(op);
        changed = true;
    }

    changed
}

// ------------------------------------------------------------------ Tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs internet: `cargo test --release live_fetch -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_fetch() {
        let t = Instant::now();
        let r = winhttp_get("api.open-meteo.com", "/v1/forecast?latitude=10.8230&longitude=106.6297&current=temperature_2m,apparent_temperature,weather_code,wind_speed_10m,is_day&daily=temperature_2m_max,temperature_2m_min,weather_code&timezone=auto&forecast_days=4");
        println!("fetch took {:?}: {:?}", t.elapsed(), r.as_ref().map(|b| b.len()));
        let b = r.expect("fetch");
        let v: Value = serde_json::from_slice(&b).expect("json");
        println!("parsed: {:?}", parse_weather_response(&v).is_some());
        assert!(parse_weather_response(&v).is_some());
    }

    #[test]
    fn test_wmo_code_mapping() {
        assert_eq!(wmo_desc(0), "Trời quang");
        assert_eq!(wmo_desc(1), "Ít mây");
        assert_eq!(wmo_desc(3), "Nhiều mây");
        assert_eq!(wmo_desc(45), "Sương mù");
        assert_eq!(wmo_desc(63), "Mưa vừa");
        assert_eq!(wmo_desc(71), "Tuyết rơi");
        assert_eq!(wmo_desc(95), "Dông sét");
    }

    #[test]
    fn test_url_encoding() {
        assert_eq!(url_encode("Hà Nội"), "H%C3%A0%20N%E1%BB%99i");
        assert_eq!(url_encode("Tokyo"), "Tokyo");
    }

    #[test]
    fn test_parse_sample_weather_json() {
        let raw = r#"{
            "latitude": 21.0285,
            "longitude": 105.8542,
            "current": {
                "temperature_2m": 26.5,
                "apparent_temperature": 28.0,
                "weather_code": 1,
                "wind_speed_10m": 9.2,
                "is_day": 1
            },
            "daily": {
                "time": ["2026-11-27", "2026-11-28", "2026-11-29", "2026-11-30"],
                "weather_code": [1, 2, 61, 0],
                "temperature_2m_max": [27.0, 28.5, 26.0, 25.5],
                "temperature_2m_min": [19.0, 20.0, 19.5, 18.0]
            }
        }"#;
        let v: Value = serde_json::from_str(raw).expect("valid json");
        let data = parse_weather_response(&v).expect("should parse");
        assert_eq!(data.current.weather_code, 1);
        assert!((data.current.temp - 26.5).abs() < 1e-4);
        assert!(data.current.is_day);
        assert_eq!(data.daily.len(), 3);
        assert_eq!(data.daily[0].date, "2026-11-28");
        assert_eq!(data.daily[0].weather_code, 2);
    }

    #[test]
    fn test_retry_timing_decision() {
        let t0 = Instant::now();

        // 1. Initial state (no previous success, no error yet) -> fetch immediately
        assert!(should_fetch(t0, t0, None, 0));

        // 2. Just succeeded -> do not fetch immediately
        assert!(!should_fetch(t0, t0, Some(t0), 0));

        // 3. 10 minutes after success -> do not fetch yet (< 30 min)
        let t_10m = t0 + Duration::from_secs(10 * 60);
        assert!(!should_fetch(t_10m, t0, Some(t0), 0));

        // 4. 30 minutes after success -> fetch
        let t_30m = t0 + Duration::from_secs(30 * 60);
        assert!(should_fetch(t_30m, t0, Some(t0), 0));

        // 5. First failure (offline): error_count = 1
        // After 1 minute: should NOT fetch yet (< 2 min)
        let t_err1 = t0;
        let t_1m = t_err1 + Duration::from_secs(60);
        assert!(!should_fetch(t_1m, t_err1, None, 1));
        // With cached data (last_success is Some), offline retry must still be 2 min:
        assert!(!should_fetch(t_1m, t_err1, Some(t0.checked_sub(Duration::from_secs(3600)).unwrap_or(t0)), 1));

        // After 2 minutes: should fetch (retry every 2 min while offline)
        let t_2m = t_err1 + Duration::from_secs(2 * 60);
        assert!(should_fetch(t_2m, t_err1, None, 1));

        // 6. Second failure: error_count = 2 (still 2 min retry)
        let t_err2 = t_2m;
        let t_err2_plus_1m = t_err2 + Duration::from_secs(60);
        assert!(!should_fetch(t_err2_plus_1m, t_err2, None, 2));
        let t_err2_plus_2m = t_err2 + Duration::from_secs(2 * 60);
        assert!(should_fetch(t_err2_plus_2m, t_err2, None, 2));

        // 7. Repeated failures: error_count >= 3 -> switch to 5 min cooldown
        let t_err3 = t_err2_plus_2m;
        let t_err3_plus_2m = t_err3 + Duration::from_secs(2 * 60);
        // At 2 minutes: should NOT fetch yet (because cooldown is now 5 min)
        assert!(!should_fetch(t_err3_plus_2m, t_err3, None, 3));
        let t_err3_plus_5m = t_err3 + Duration::from_secs(5 * 60);
        assert!(should_fetch(t_err3_plus_5m, t_err3, None, 3));

        // 8. Error count = 5 (still repeated failures) -> 5 min cooldown
        assert!(!should_fetch(t_err3_plus_2m, t_err3, None, 5));
        assert!(should_fetch(t_err3_plus_5m, t_err3, None, 5));
    }
}
