//! Dekodowanie obrazów DICOM i zamiana na piksele do wyświetlenia (okno/poziom, PNG, mozaika).

use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use dicom_core::dictionary::{DataDictionary, DataDictionaryEntry};
use dicom_core::header::Header;
use dicom_core::value::Value;
use dicom_core::VR;
use dicom_dictionary_std::{StandardDataDictionary, tags};
use dicom_object::{DefaultDicomObject, open_file};
use dicom_pixeldata::PixelDecoder;

use crate::library::{floats, text};

pub enum Pixels {
    /// Wartości po przeskalowaniu (Rescale Slope/Intercept).
    Gray(Vec<f32>),
    /// Obraz kolorowy RGB, 8 bitów na kanał.
    Rgb(Vec<u8>),
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    /// Okno zapisane w pliku przez aparat (środek, szerokość).
    pub dicom_window: Option<(f32, f32)>,
    /// Wszystkie okna zapisane w pliku (środek, szerokość, opis).
    pub dicom_windows: Vec<(f32, f32, String)>,
    /// Okno wyliczone automatycznie z rozkładu jasności.
    pub auto_window: (f32, f32),
    pub min: f32,
    pub max: f32,
    /// MONOCHROME1: większa wartość = ciemniej.
    pub inverted: bool,
}

impl Frame {
    pub fn default_window(&self) -> (f32, f32) {
        self.dicom_window.unwrap_or(self.auto_window)
    }

    /// Najmniejsza sensowna szerokość okna – zależna od zakresu wartości,
    /// bo mapy parametryczne mogą mieć wartości rzędu 0,001.
    pub fn window_eps(&self) -> f32 {
        window_eps(self.min, self.max)
    }
}

pub fn window_eps(min: f32, max: f32) -> f32 {
    let range = max - min;
    if range.is_finite() { (range * 1e-3).max(f32::MIN_POSITIVE) } else { f32::MIN_POSITIVE }
}

pub fn load_frame(path: &Path, frame: u32) -> Result<Frame> {
    let obj = open_file(path).with_context(|| t!("err.image.open", path = path.display()))?;
    frame_from_object(&obj, frame)
}

pub fn frame_from_object(obj: &DefaultDicomObject, frame: u32) -> Result<Frame> {
    let decoded = obj
        .decode_pixel_data_frame(frame)
        .map_err(|e| anyhow!(t!("err.image.decode", error = e)))?;
    let width = decoded.columns();
    let height = decoded.rows();
    let photometric = text(obj, tags::PHOTOMETRIC_INTERPRETATION).to_uppercase();
    if decoded.samples_per_pixel() >= 3 {
        let img = decoded
            .to_dynamic_image(0)
            .map_err(|e| anyhow!(t!("err.image.convert_color", error = e)))?
            .to_rgb8();
        return Ok(Frame {
            width,
            height,
            pixels: Pixels::Rgb(img.into_raw()),
            dicom_window: None,
            dicom_windows: Vec::new(),
            auto_window: (127.5, 255.0),
            min: 0.0,
            max: 255.0,
            inverted: false,
        });
    }
    let values: Vec<f32> = decoded
        .to_vec_frame::<f32>(0)
        .map_err(|e| anyhow!(t!("err.image.read_pixels", error = e)))?;
    let (min, max) = values
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), &v| (a.min(v), b.max(v)));
    let centers = floats(obj, tags::WINDOW_CENTER).unwrap_or_default();
    let widths = floats(obj, tags::WINDOW_WIDTH).unwrap_or_default();
    let explanations: Vec<String> = text(obj, tags::WINDOW_CENTER_WIDTH_EXPLANATION)
        .split('\\')
        .map(|s| s.trim().to_string())
        .collect();
    let dicom_windows: Vec<(f32, f32, String)> = centers
        .iter()
        .zip(widths.iter())
        .enumerate()
        .filter(|(_, (c, w))| **w > 0.0 && w.is_finite() && c.is_finite())
        .map(|(i, (c, w))| (*c as f32, *w as f32, explanations.get(i).cloned().unwrap_or_default()))
        .collect();
    let dicom_window = dicom_windows.first().map(|(c, w, _)| (*c, *w));
    let auto_window = auto_window(&values, min, max);
    Ok(Frame {
        width,
        height,
        pixels: Pixels::Gray(values),
        dicom_window,
        dicom_windows,
        auto_window,
        min,
        max,
        inverted: photometric == "MONOCHROME1",
    })
}

/// Okno z percentyli 1–99,5% (z pominięciem tła o wartości minimalnej) – dobre dla MRI.
fn auto_window(values: &[f32], min: f32, max: f32) -> (f32, f32) {
    if !(max > min) {
        return (min, 1.0);
    }
    const BINS: usize = 4096;
    let scale = (BINS - 1) as f32 / (max - min);
    let mut hist = vec![0u32; BINS];
    for &v in values {
        hist[((v - min) * scale) as usize] += 1;
    }
    hist[0] = 0; // tło
    let total: u64 = hist.iter().map(|&c| c as u64).sum();
    if total == 0 {
        return ((min + max) / 2.0, max - min);
    }
    let pick = |p: f64| {
        let target = (total as f64 * p) as u64;
        let mut acc = 0u64;
        for (i, &c) in hist.iter().enumerate() {
            acc += c as u64;
            if acc >= target {
                return min + i as f32 / scale;
            }
        }
        max
    };
    let lo = pick(0.01);
    let hi = pick(0.995).max(lo + window_eps(min, max));
    ((lo + hi) / 2.0, hi - lo)
}

/// Zamiana wartości na 0–255 zgodnie z oknem (środek, szerokość).
#[inline]
pub fn apply_window(v: f32, center: f32, width: f32, invert: bool) -> u8 {
    let lo = center - width / 2.0;
    let t = ((v - lo) / width.max(f32::MIN_POSITIVE)).clamp(0.0, 1.0);
    let g = (t * 255.0 + 0.5) as u8;
    if invert { 255 - g } else { g }
}

/// Mapa kolorów dla obrazów w skali szarości.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum Colormap {
    #[default]
    Gray,
    Hot,
    Bone,
    Rainbow,
    Cool,
}

impl Colormap {
    pub const ALL: [Colormap; 5] = [Colormap::Gray, Colormap::Hot, Colormap::Bone, Colormap::Rainbow, Colormap::Cool];

    pub fn label(&self) -> &'static str {
        match self {
            Colormap::Gray => t!("colormap.gray"),
            Colormap::Hot => t!("colormap.hot"),
            Colormap::Bone => t!("colormap.bone"),
            Colormap::Rainbow => t!("colormap.rainbow"),
            Colormap::Cool => t!("colormap.cool"),
        }
    }

    /// Tablica 256 kolorów RGB.
    pub fn lut(&self) -> [[u8; 3]; 256] {
        let mut lut = [[0u8; 3]; 256];
        for (i, e) in lut.iter_mut().enumerate() {
            let t = i as f32 / 255.0;
            let (r, g, b) = match self {
                Colormap::Gray => (t, t, t),
                Colormap::Hot => ((t * 3.0).min(1.0), (t * 3.0 - 1.0).clamp(0.0, 1.0), (t * 3.0 - 2.0).clamp(0.0, 1.0)),
                Colormap::Bone => {
                    let r = if t < 0.75 { t * 0.875 } else { 0.65625 + (t - 0.75) * 1.375 };
                    let g = if t < 0.375 { t * 0.875 } else if t < 0.75 { 0.328125 + (t - 0.375) * 1.2083 } else { 0.78125 + (t - 0.75) * 0.875 };
                    let b = if t < 0.375 { t * 1.2083 } else { 0.453125 + (t - 0.375) * 0.875 };
                    (r.min(1.0), g.min(1.0), b.min(1.0))
                }
                Colormap::Rainbow => {
                    // niebieski → cyjan → zielony → żółty → czerwony
                    let h = (1.0 - t) * 240.0;
                    hsv(h, 1.0, if t == 0.0 { 0.0 } else { 1.0 })
                }
                Colormap::Cool => (t, 1.0 - t * 0.5, 1.0),
            };
            *e = [(r * 255.0 + 0.5) as u8, (g * 255.0 + 0.5) as u8, (b * 255.0 + 0.5) as u8];
        }
        lut
    }
}

fn hsv(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

/// Piksele RGBA po zastosowaniu okna (i ewentualnie mapy kolorów).

pub fn render_rgba_cmap(frame: &Frame, center: f32, width: f32, invert: bool, cmap: Colormap) -> Vec<u8> {
    use rayon::prelude::*;
    let n = (frame.width * frame.height) as usize;
    let mut out = vec![255u8; n * 4];
    match &frame.pixels {
        Pixels::Gray(v) => {
            let inv = invert ^ frame.inverted;
            let lut = cmap.lut();
            out.par_chunks_mut(4 * 4096)
                .zip(v.par_chunks(4096))
                .for_each(|(o, src)| {
                    for (px, &p) in o.chunks_exact_mut(4).zip(src) {
                        let c = lut[apply_window(p, center, width, inv) as usize];
                        px[0] = c[0];
                        px[1] = c[1];
                        px[2] = c[2];
                    }
                });
        }
        Pixels::Rgb(v) => {
            for (px, s) in out.chunks_exact_mut(4).zip(v.chunks_exact(3)) {
                for k in 0..3 {
                    px[k] = if invert { 255 - s[k] } else { s[k] };
                }
            }
        }
    }
    out
}

pub fn render_gray8(frame: &Frame, center: f32, width: f32, invert: bool) -> Vec<u8> {
    match &frame.pixels {
        Pixels::Gray(v) => {
            let inv = invert ^ frame.inverted;
            v.iter().map(|&p| apply_window(p, center, width, inv)).collect()
        }
        Pixels::Rgb(v) => v
            .chunks_exact(3)
            .map(|p| {
                let g = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) as u8;
                if invert { 255 - g } else { g }
            })
            .collect(),
    }
}

/// Skalowanie obrazu w skali szarości (dwuliniowe), z uwzględnieniem różnych odstępów pikseli.
pub fn resize_gray(src: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let img = image::GrayImage::from_raw(w, h, src.to_vec()).expect("rozmiar bufora");
    image::imageops::resize(&img, nw.max(1), nh.max(1), image::imageops::FilterType::Triangle).into_raw()
}

pub fn encode_png_gray(data: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let img = image::GrayImage::from_raw(w, h, data.to_vec()).ok_or_else(|| anyhow!(t!("err.image.bad_size")))?;
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)?;
    Ok(buf.into_inner())
}


/// Wymiary docelowe tak, by dłuższy bok miał `max_side` pikseli, z korektą proporcji
/// dla pikseli niekwadratowych (`pixel_spacing` = (wiersze, kolumny) w mm).
pub fn target_size(w: u32, h: u32, pixel_spacing: Option<(f64, f64)>, max_side: u32) -> (u32, u32) {
    let (sr, sc) = pixel_spacing.unwrap_or((1.0, 1.0));
    let phys_w = w as f64 * sc;
    let phys_h = h as f64 * sr;
    let scale = max_side as f64 / phys_w.max(phys_h);
    (
        ((phys_w * scale).round() as u32).max(1),
        ((phys_h * scale).round() as u32).max(1),
    )
}

// --- małe cyfry do podpisywania mozaiki -------------------------------------------------

const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

/// Rysuje liczbę w lewym górnym rogu (biały tekst na czarnym tle).
pub fn draw_number(buf: &mut [u8], stride: u32, x0: u32, y0: u32, n: usize, scale: u32) {
    let s = n.to_string();
    let cw = 4 * scale;
    let box_w = s.len() as u32 * cw + scale;
    let box_h = 7 * scale;
    for y in y0..y0 + box_h {
        for x in x0..x0 + box_w {
            if let Some(p) = buf.get_mut((y * stride + x) as usize) {
                *p = 0;
            }
        }
    }
    for (i, ch) in s.chars().enumerate() {
        let d = ch.to_digit(10).unwrap() as usize;
        for (row, bits) in DIGITS[d].iter().enumerate() {
            for col in 0..3u32 {
                if bits & (0b100 >> col) != 0 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let x = x0 + scale + i as u32 * cw + col * scale + dx;
                            let y = y0 + scale + row as u32 * scale + dy;
                            if let Some(p) = buf.get_mut((y * stride + x) as usize) {
                                *p = 255;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Mozaika przekrojów w skali szarości z numerami w rogach. Zwraca (piksele, szerokość, wysokość).
pub fn render_montage(
    frames: &[(&Frame, usize)],
    window: (f32, f32),
    invert: bool,
    spacing: Option<(f64, f64)>,
    tile: u32,
    cols: u32,
) -> (Vec<u8>, u32, u32) {
    let cols = cols.max(1);
    let rows = (frames.len() as u32).div_ceil(cols).max(1);
    let gap = 4u32;
    let canvas_w = cols * tile + (cols - 1) * gap;
    let canvas_h = rows * tile + (rows - 1) * gap;
    let mut canvas = vec![40u8; (canvas_w * canvas_h) as usize];
    let label_scale = (tile / 64).max(2);
    for (k, (frame, number)) in frames.iter().enumerate() {
        let gray = render_gray8(frame, window.0, window.1, invert);
        let (tw, th) = target_size(frame.width, frame.height, spacing, tile);
        let scaled = resize_gray(&gray, frame.width, frame.height, tw, th);
        let cx = (k as u32 % cols) * (tile + gap);
        let cy = (k as u32 / cols) * (tile + gap);
        let ox = cx + (tile - tw) / 2;
        let oy = cy + (tile - th) / 2;
        for y in 0..th {
            let dst = ((oy + y) * canvas_w + ox) as usize;
            canvas[dst..dst + tw as usize].copy_from_slice(&scaled[(y * tw) as usize..((y + 1) * tw) as usize]);
        }
        draw_number(&mut canvas, canvas_w, cx, cy, *number, label_scale);
    }
    (canvas, canvas_w, canvas_h)
}

/// Lista elementów nagłówka DICOM jako tekst (bez danych binarnych i obrazu).
/// W trybie anonimowym wartości mają tylko pola z listy dozwolonych ([`is_shareable`]).
pub fn dump_tags(path: &Path, anonymize: bool) -> Result<String> {
    let obj = dicom_object::OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .open_file(path)?;
    let dict = StandardDataDictionary;
    let secrets = if anonymize { Secrets::from_object(&obj) } else { Secrets::default() };
    let mut out = String::new();
    for el in obj.iter() {
        let tag = el.tag();
        if tag.group() % 2 == 1 {
            continue; // prywatne tagi producenta
        }
        let name = dict
            .by_tag(tag)
            .map(|e| e.alias().to_string())
            .unwrap_or_else(|| "?".into());
        let value = match el.value() {
            Value::Sequence(seq) => format!("<sequence, {} items>", seq.items().len()),
            Value::PixelSequence(_) => continue,
            // zrzut tagów jest techniczny i trafia też do MCP – opisy po angielsku
            Value::Primitive(_) if anonymize && !is_shareable(tag, el.vr()) => "[hidden]".to_string(),
            Value::Primitive(_) => {
                if matches!(el.vr(), VR::OB | VR::OW | VR::OF | VR::OD | VR::UN) {
                    continue;
                }
                let s = secrets.redact(&el.to_str().map(|s| s.to_string()).unwrap_or_default());
                if s.len() > 200 { format!("{}…", &s[..s.char_indices().nth(200).map(|x| x.0).unwrap_or(s.len())]) } else { s }
            }
        };
        out.push_str(&format!(
            "({:04X},{:04X}) {}: {}\n",
            tag.group(),
            tag.element(),
            name,
            value.trim()
        ));
    }
    Ok(out)
}

/// Czy wartość elementu można pokazać bez ryzyka wskazania pacjenta, personelu albo placówki.
/// To lista dozwolonych: pole nieznane albo opisowe jest ukryte, dopóki go tu nie dopiszemy.
pub fn is_shareable(tag: dicom_object::Tag, vr: VR) -> bool {
    let (g, e) = (tag.group(), tag.element());
    // liczby i kody z ustalonej listy – bez dowolnego tekstu, dat i identyfikatorów
    let technical = matches!(
        vr,
        VR::DS | VR::IS | VR::FD | VR::FL | VR::US | VR::SS | VR::UL | VR::SL | VR::UV | VR::SV | VR::CS | VR::AT
    );
    match g {
        0x0008 => matches!(
            e,
            0x0005 // SpecificCharacterSet
                | 0x0008 // ImageType
                | 0x0016 // SOPClassUID
                | 0x0020..=0x0023 // daty badania, serii, akwizycji i obrazu
                | 0x002A // AcquisitionDateTime
                | 0x0030..=0x0033 // godziny
                | 0x0060 // Modality
                | 0x0064 // ConversionType
                | 0x0070 // Manufacturer
                | 0x103E // SeriesDescription
                | 0x1090 // ManufacturerModelName
        ),
        // z grupy pacjenta tylko płeć, wiek, wzrost i waga
        0x0010 => matches!(e, 0x0040 | 0x1010 | 0x1020 | 0x1030),
        0x0018 => {
            technical
                || matches!(
                    e,
                    0x0010 // ContrastBolusAgent
                        | 0x0024 // SequenceName
                        | 0x1020 // SoftwareVersions
                        | 0x1250 // ReceiveCoilName
                        | 0x1251 // TransmitCoilName
                        | 0x9005 // PulseSequenceName
                )
        }
        0x0020 => technical,
        // 1055: opis okna (np. „BRAIN”)
        0x0028 => technical || e == 0x1055,
        0x2050 => technical,
        _ => false,
    }
}

/// Typ wartości według słownika DICOM (nieznane pola: UN).
pub fn dictionary_vr(tag: dicom_object::Tag) -> VR {
    StandardDataDictionary.by_tag(tag).map_or(VR::UN, |e| e.vr().relaxed())
}

/// Słowa wskazujące pacjenta (nazwisko, identyfikator, data urodzenia), usuwane z pól opisowych.
#[derive(Clone, Default)]
pub struct Secrets(Vec<String>);

impl Secrets {
    pub fn new<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut v: Vec<String> = values
            .into_iter()
            .flat_map(|s| s.split(|c: char| !c.is_alphanumeric()))
            .filter(|w| w.chars().count() >= 3)
            .map(str::to_lowercase)
            .collect();
        v.sort();
        v.dedup();
        Self(v)
    }

    pub fn from_object(obj: &DefaultDicomObject) -> Self {
        let values = [
            tags::PATIENT_NAME,
            tags::PATIENT_ID,
            tags::OTHER_PATIENT_NAMES,
            tags::PATIENT_BIRTH_DATE,
            tags::PATIENT_BIRTH_NAME,
            tags::ACCESSION_NUMBER,
        ]
        .map(|t| text(obj, t));
        Self::new(values.iter().map(String::as_str))
    }

    /// Zastępuje te słowa napisem „[hidden]”.
    pub fn redact(&self, s: &str) -> String {
        if self.0.is_empty() {
            return s.to_string();
        }
        let mut out = String::with_capacity(s.len());
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut String| {
            if self.0.binary_search(&word.to_lowercase()).is_ok() {
                out.push_str("[hidden]");
            } else {
                out.push_str(word);
            }
            word.clear();
        };
        for c in s.chars() {
            if c.is_alphanumeric() {
                word.push(c);
            } else {
                flush(&mut word, &mut out);
                out.push(c);
            }
        }
        flush(&mut word, &mut out);
        out
    }
}

/// Wycinek obrazu [x, y, szerokość, wysokość] w pikselach oryginału, przycięty do krawędzi. None, gdy leży poza obrazem.
pub fn crop(frame: &Frame, [x, y, w, h]: [u32; 4]) -> Option<(Frame, [u32; 4])> {
    let x1 = x.saturating_add(w).min(frame.width);
    let y1 = y.saturating_add(h).min(frame.height);
    if x >= x1 || y >= y1 {
        return None;
    }
    fn cut<T: Copy>(v: &[T], stride: u32, r: [u32; 4], ch: usize) -> Vec<T> {
        let [x, y, x1, y1] = r.map(|n| n as usize);
        (y..y1).flat_map(|yy| &v[(yy * stride as usize + x) * ch..(yy * stride as usize + x1) * ch]).copied().collect()
    }
    let r = [x, y, x1, y1];
    let pixels = match &frame.pixels {
        Pixels::Gray(v) => Pixels::Gray(cut(v, frame.width, r, 1)),
        Pixels::Rgb(v) => Pixels::Rgb(cut(v, frame.width, r, 3)),
    };
    // okno i zakres zostają z całego obrazu, żeby wycinek miał tę samą jasność
    let out = Frame { width: x1 - x, height: y1 - y, pixels, dicom_windows: frame.dicom_windows.clone(), ..*frame };
    Some((out, [x, y, x1 - x, y1 - y]))
}

/// Statystyki wartości pikseli w obszarze.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionStats {
    pub mean: f64,
    /// Odchylenie standardowe populacji (dzielone przez n).
    pub sd: f64,
    pub median: f64,
    pub min: f32,
    pub max: f32,
    pub count: usize,
}

/// Statystyki w prostokącie albo wpisanej w niego elipsie (współrzędne w pikselach obrazu).
/// Do elipsy należą piksele, których środek leży wewnątrz. None poza obrazem i dla obrazu kolorowego.
pub fn region_stats(frame: &Frame, x: u32, y: u32, w: u32, h: u32, ellipse: bool) -> Option<RegionStats> {
    let Pixels::Gray(v) = &frame.pixels else { return None };
    let x1 = x.saturating_add(w).min(frame.width);
    let y1 = y.saturating_add(h).min(frame.height);
    let (cx, cy) = (x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0);
    let mut vals = Vec::new();
    for yy in y..y1 {
        for xx in x..x1 {
            let (dx, dy) = ((xx as f64 + 0.5 - cx) / (w as f64 / 2.0), (yy as f64 + 0.5 - cy) / (h as f64 / 2.0));
            if !ellipse || dx * dx + dy * dy <= 1.0 {
                vals.push(v[yy as usize * frame.width as usize + xx as usize]);
            }
        }
    }
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f32::total_cmp);
    let n = vals.len();
    let mean = vals.iter().map(|&p| p as f64).sum::<f64>() / n as f64;
    let sd = (vals.iter().map(|&p| (p as f64 - mean).powi(2)).sum::<f64>() / n as f64).sqrt();
    let median = (vals[(n - 1) / 2] as f64 + vals[n / 2] as f64) / 2.0;
    Some(RegionStats { mean, sd, median, min: vals[0], max: vals[n - 1], count: n })
}


#[cfg(test)]
mod tests {
    use super::*;
    use dicom_object::Tag;

    #[test]
    fn auto_window_handles_small_value_range() {
        let values: Vec<f32> = (0..1000).map(|i| i as f32 * 3e-6).collect();
        let (c, w) = auto_window(&values, 0.0, values[999]);
        assert!(w > 0.0 && w < 0.004, "szerokość {w}");
        assert!(c > 0.0 && c < 0.003, "środek {c}");
        // piksel w środku zakresu nie może być czarny
        assert!(apply_window(0.0015, c, w, false) > 100);
    }

    #[test]
    fn only_allowed_tags_are_shared() {
        for (t, vr) in [
            (tags::PATIENT_NAME, VR::PN),
            (tags::PATIENT_ID, VR::LO),
            (tags::PATIENT_BIRTH_DATE, VR::DA),
            (Tag(0x0010, 0x1000), VR::LO), // OtherPatientIDs (np. PESEL)
            (tags::PATIENT_COMMENTS, VR::LT),
            (tags::INSTITUTION_NAME, VR::LO),
            (tags::REFERRING_PHYSICIAN_NAME, VR::PN),
            (tags::OPERATORS_NAME, VR::PN),
            (tags::ACCESSION_NUMBER, VR::SH),
            (tags::STATION_NAME, VR::SH),
            (tags::STUDY_ID, VR::SH),
            (tags::STUDY_DESCRIPTION, VR::LO),
            (tags::ADMITTING_DIAGNOSES_DESCRIPTION, VR::LO),
            (tags::DEVICE_SERIAL_NUMBER, VR::LO),
            (tags::PROTOCOL_NAME, VR::LO),
            (tags::IMAGE_COMMENTS, VR::LT),
            (tags::STUDY_INSTANCE_UID, VR::UI),
            (tags::FRAME_OF_REFERENCE_UID, VR::UI),
            (tags::RETRIEVE_AE_TITLE, VR::AE),
            (tags::CLINICAL_TRIAL_SPONSOR_NAME, VR::LO),
            (tags::REQUESTING_PHYSICIAN, VR::PN),
            (Tag(0x0018, 0x9999), VR::LO), // nieznane pole opisowe
        ] {
            assert!(!is_shareable(t, vr), "{t} powinien być ukryty");
        }
        for (t, vr) in [
            (tags::PATIENT_SEX, VR::CS),
            (tags::PATIENT_AGE, VR::AS),
            (tags::STUDY_DATE, VR::DA),
            (tags::SERIES_DESCRIPTION, VR::LO),
            (tags::REPETITION_TIME, VR::DS),
            (tags::PIXEL_SPACING, VR::DS),
            (tags::IMAGE_POSITION_PATIENT, VR::DS),
            (tags::INSTANCE_NUMBER, VR::IS),
        ] {
            assert!(is_shareable(t, vr), "{t} nie powinien być ukryty");
        }
    }

    #[test]
    fn patient_words_are_redacted() {
        let s = Secrets::new(["TESTOWA^ŻANETA^M", "PH-0001"]);
        assert_eq!(s.redact("T2 testowa_Żaneta (0001) M"), "T2 [hidden]_[hidden] ([hidden]) M");
        assert_eq!(s.redact("T2 TSE sag"), "T2 TSE sag");
    }

    fn gradient() -> Frame {
        Frame {
            width: 10,
            height: 8,
            pixels: Pixels::Gray((0..80).map(|i| i as f32).collect()),
            dicom_window: None,
            dicom_windows: Vec::new(),
            auto_window: (40.0, 80.0),
            min: 0.0,
            max: 79.0,
            inverted: false,
        }
    }

    #[test]
    fn crop_takes_the_right_pixels() {
        let (f, r) = crop(&gradient(), [8, 6, 100, u32::MAX]).unwrap();
        assert_eq!(r, [8, 6, 2, 2]);
        let Pixels::Gray(v) = f.pixels else { unreachable!() };
        assert_eq!(v, vec![68.0, 69.0, 78.0, 79.0]);
        assert!(crop(&gradient(), [10, 0, 1, 1]).is_none());
        assert!(crop(&gradient(), [0, 0, 0, 5]).is_none());
    }

    #[test]
    fn region_statistics() {
        let f = gradient();
        let r = region_stats(&f, 0, 0, 2, 2, false).unwrap(); // 0, 1, 10, 11
        assert_eq!((r.mean, r.median, r.min, r.max, r.count), (5.5, 5.5, 0.0, 11.0, 4));
        assert!((r.sd - 25.25f64.sqrt()).abs() < 1e-9);
        // elipsa 4×4: bez czterech narożników
        assert_eq!(region_stats(&f, 0, 0, 4, 4, true).unwrap().count, 12);
        assert!(region_stats(&f, 10, 0, 5, 5, false).is_none());
        assert_eq!(region_stats(&f, 9, 7, u32::MAX, u32::MAX, false).unwrap().count, 1);
    }
}
