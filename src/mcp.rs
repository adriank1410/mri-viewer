//! Serwer MCP (stdio), dzięki któremu Claude może przeglądać badania.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use base64::Engine;
use rayon::prelude::*;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;

use crate::cache::FrameCache;
use crate::anonymize;
use crate::imaging::{self, Frame, Secrets};
use crate::library::{self, Library, Plane, Series, Study, fmt_date};
use crate::mpr;

const INSTRUCTIONS: &str = "This server gives access to medical imaging studies (DICOM, typically MRI) \
stored on the user's computer, for informational and educational viewing. Workflow: call list_series first, then \
view_montage to get an overview of a series, then view_slice for detail. Slice numbers are 1-based. Coordinates in all \
tools are pixels of the ORIGINAL image, counted from its top-left corner; returned PNGs are scaled, so convert with the \
formula given next to each image. Use map_point to find the same place in another series. Images are \
rendered as PNG with a window (brightness/contrast) that you can change via window_center/window_width. \
view_slice, view_montage and view_reformat can also save the PNG to a file on the user's computer (save_path); \
with return_image=false the file is only saved, which is useful for exporting many images. Existing files are never overwritten and the studies are never changed. \
export_anonymized makes a copy of the DICOM files without personal data for analysis outside this program. \
IMPORTANT: this software is a general-purpose image viewer, not a medical device. It is not intended for diagnosis, \
screening, monitoring or treatment decisions, and its measurements and statistics are approximate. When describing \
what is visible, explain anatomy and imaging terms in plain language, be explicit about uncertainty, do not present \
your interpretation as a diagnosis, and remind the user that the radiologist's report and their doctor are \
authoritative. Patient-identifying fields are hidden unless the server was started with --show-patient. While they \
are hidden, series that may have patient data burned into the pixels (screen captures, scanned documents, \
annotated images) cannot be viewed, and file paths are not shown.";

#[derive(Clone)]
pub struct MriServer {
    lib: Arc<RwLock<Library>>,
    /// Skąd pochodzi otwarty folder albo dlaczego nie dało się go otworzyć (bez ścieżki).
    folder_note: Arc<RwLock<String>>,
    /// Fałsz, dopóki trwa przeglądanie folderu podanego przy starcie.
    ready: tokio::sync::watch::Receiver<bool>,
    cache: Arc<FrameCache>,
    anonymize: bool,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OpenFolderArgs {
    /// Absolute path to a folder containing DICOM files (e.g. a copied CD with DICOMDIR). Scanned recursively.
    pub path: String,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ListArgs {
    /// Show only this study (1-based number from the full list).
    pub study: Option<usize>,
    /// Show only series in this plane: "axial", "coronal", "sagittal" or "oblique".
    pub plane: Option<String>,
    /// Also describe localizer (scout) series. By default only their ids are listed.
    pub include_localizers: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SeriesArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// List the position of every slice (long for big series). By default only the range and spacing are given.
    pub all_positions: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WindowArgs {
    /// Window center (level). Omit to use the scanner's stored value or an automatic one.
    pub window_center: Option<f32>,
    /// Window width (contrast). Smaller = more contrast.
    pub window_width: Option<f32>,
    /// Invert grey levels.
    pub invert: Option<bool>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct OutputArgs {
    /// Optional: also save the PNG to this file on the user's computer. Absolute path or one starting with
    /// "~/" (home folder); ".png" is added if there is no extension. Missing folders are created. An existing file
    /// is never overwritten: choose a new name.
    pub save_path: Option<String>,
    /// Return the image in the response (default true). Set to false together with save_path to export
    /// files without using context.
    pub return_image: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ViewSliceArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// 1-based slice number. Defaults to the middle slice.
    pub slice: Option<usize>,
    /// Longest side of the returned PNG in pixels (default 768, max 2048).
    pub size: Option<u32>,
    #[serde(flatten)]
    pub window: WindowArgs,
    /// Optional crop/zoom region in ORIGINAL image pixel coordinates: [x, y, width, height].
    pub region: Option<[u32; 4]>,
    #[serde(flatten)]
    pub output: OutputArgs,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MontageArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// How many slices to show (default 16, max 49). They are evenly spread between first and last.
    pub count: Option<usize>,
    /// First slice (1-based, default 1).
    pub first: Option<usize>,
    /// Last slice (1-based, default = last slice of the series).
    pub last: Option<usize>,
    /// Exact slice numbers to show, in this order (max 49). Replaces count, first and last.
    pub slices: Option<Vec<usize>>,
    /// Optional crop/zoom region, the same in every tile, in ORIGINAL image pixel coordinates: [x, y, width, height].
    pub region: Option<[u32; 4]>,
    /// Tile size in pixels (default 256).
    pub tile: Option<u32>,
    #[serde(flatten)]
    pub window: WindowArgs,
    #[serde(flatten)]
    pub output: OutputArgs,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TagsArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// 1-based slice number (default 1).
    pub slice: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct Region {
    /// Bounding rectangle in original image pixel coordinates.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Use the ellipse inscribed in the rectangle instead of the whole rectangle (default false).
    pub ellipse: Option<bool>,
    /// Optional name shown in the result.
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RegionArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// 1-based slice number.
    pub slice: usize,
    /// One or more regions (max 50). With several, each mean is also given as a ratio to the first (reference) region.
    pub regions: Vec<Region>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MapPointArgs {
    /// Series id from list_series in which the point is given.
    pub series_id: usize,
    /// 1-based slice number.
    pub slice: usize,
    /// Point in original image pixel coordinates.
    pub x: f64,
    pub y: f64,
    /// Series to find the point in. Default: all series that share the same patient coordinate system.
    pub target_series_ids: Option<Vec<usize>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AnonymizeArgs {
    /// New or empty folder for the copy: an absolute path or one starting with "~/". It must be outside the study folder.
    pub folder: String,
    /// Series ids to copy. Default: all series.
    pub series_ids: Option<Vec<usize>>,
    /// Keep the real dates (default false: all dates are shifted back by the same random number of days, so the
    /// intervals between studies stay correct).
    pub keep_dates: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DistanceArgs {
    /// Series id from list_series.
    pub series_id: usize,
    /// Points in original image pixel coordinates.
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReformatArgs {
    /// Series id from list_series (must be a stack of parallel slices).
    pub series_id: usize,
    /// Target plane: "axial", "coronal" or "sagittal" (must differ from the acquisition plane).
    pub plane: String,
    /// 1-based position in the new plane (default: middle). list returned in the text.
    pub position: Option<usize>,
    /// Longest side of the PNG (default 768).
    pub size: Option<u32>,
    #[serde(flatten)]
    pub window: WindowArgs,
    #[serde(flatten)]
    pub output: OutputArgs,
}

fn err(msg: impl std::fmt::Display) -> McpError {
    McpError::internal_error(msg.to_string(), None)
}

fn png_block(png: Vec<u8>) -> ContentBlock {
    ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(png), "image/png")
}

/// Ścieżka bezwzględna; „~/” oznacza folder domowy.
fn expand_path(raw: &str, home: Option<PathBuf>) -> Result<PathBuf, McpError> {
    let path = if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
        let home = home.ok_or_else(|| err("Cannot find the home folder for a path starting with ~"))?;
        home.join(raw[1..].trim_start_matches(['/', '\\']))
    } else {
        PathBuf::from(raw)
    };
    if !path.is_absolute() {
        return Err(err("The path must be absolute (or start with ~/)"));
    }
    Ok(path)
}

/// Ścieżka docelowa zapisu: bezwzględna albo od „~/”, zawsze z rozszerzeniem .png.
fn resolve_save_path(raw: &str, home: Option<PathBuf>) -> Result<PathBuf, McpError> {
    let raw = raw.trim();
    let mut path = expand_path(raw, home)?;
    if raw == "~" || path.file_name().is_none() || raw.ends_with(['/', '\\']) {
        return Err(err("save_path must include a file name, e.g. ~/Desktop/slice.png"));
    }
    match path.extension().and_then(|e| e.to_str()) {
        None => {
            path.set_extension("png");
        }
        Some(e) if e.eq_ignore_ascii_case("png") => {}
        Some(e) => return Err(err(format!("save_path must end with .png (got .{e})"))),
    }
    if path.is_dir() {
        return Err(err("save_path points to a folder"));
    }
    Ok(path)
}

/// Dlaczego folderu nie da się otworzyć. None, gdy wszystko w porządku.
fn folder_problem(path: &std::path::Path) -> Option<&'static str> {
    use std::io::ErrorKind;
    let reason = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => "the folder does not exist (it may have been moved or renamed)",
        ErrorKind::PermissionDenied => {
            "no permission to read the folder (on macOS: System Settings > Privacy & Security > Files and Folders)"
        }
        _ => "the folder cannot be read",
    };
    match std::fs::metadata(path) {
        Err(e) => Some(reason(e)),
        Ok(m) if !m.is_dir() => Some("this is a file, not a folder"),
        Ok(_) => std::fs::read_dir(path).err().map(reason),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Wynik narzędzia z obrazem: opcjonalny zapis na dysk i opcjonalne pominięcie obrazu w odpowiedzi.
async fn image_result(mut info: String, png: Vec<u8>, out: &OutputArgs) -> Result<CallToolResult, McpError> {
    let return_image = out.return_image.unwrap_or(true);
    if !return_image && out.save_path.is_none() {
        return Err(err("Nothing to do: return_image is false and no save_path was given."));
    }
    if let Some(raw) = &out.save_path {
        let path = resolve_save_path(raw, home_dir())?;
        let bytes = png.clone();
        let target = path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // create_new: nie nadpisuje pliku i nie idzie za dowiązaniem
            use std::io::Write as _;
            std::fs::File::create_new(&target)?.write_all(&bytes)
        })
        .await
        .map_err(err)?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                err(format!("{} already exists and was not changed. Choose another file name.", path.display()))
            } else {
                err(format!("Cannot save the image to {}: {e}", path.display()))
            }
        })?;
        let _ = write!(info, " Saved PNG ({} bytes) to {}.", png.len(), path.display());
    }
    let mut content = vec![ContentBlock::text(info)];
    if return_image {
        content.push(png_block(png));
    }
    Ok(CallToolResult::success(content))
}

fn fmt_opt(v: Option<f64>, unit: &str) -> String {
    v.map(|x| format!("{:.4}", x).trim_end_matches('0').trim_end_matches('.').to_string() + unit)
        .unwrap_or_else(|| "?".into())
}

fn pick_window(frame: &Frame, w: &WindowArgs) -> (f32, f32, bool) {
    let (c0, w0) = frame.default_window();
    (
        w.window_center.unwrap_or(c0),
        // minimum zależne od zakresu wartości (mapy parametryczne bywają rzędu 0,001)
        // podana szerokość tylko > 0; minimum zależne od zakresu dotyczy okna domyślnego
        w.window_width.map_or(w0.max(frame.window_eps()), |ww| ww.max(f32::MIN_POSITIVE)),
        w.invert.unwrap_or(false),
    )
}

/// Liczba z 3–4 cyframi znaczącymi, także dla bardzo małych wartości.
fn fmt_val(v: f32) -> String {
    let a = v.abs();
    if !a.is_finite() || a < 1e-12 {
        return if a.is_finite() { "0".into() } else { format!("{v}") };
    }
    let dec = (3 - a.log10().floor() as i32).clamp(0, 12) as usize;
    let s = format!("{v:.dec$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// Nazwa strony ciała, w którą wskazuje kierunek w układzie LPS.
fn side_name(v: [f64; 3]) -> &'static str {
    let a = [v[0].abs(), v[1].abs(), v[2].abs()];
    if a[0] >= a[1] && a[0] >= a[2] {
        if v[0] > 0.0 { "patient left" } else { "patient right" }
    } else if a[1] >= a[2] {
        if v[1] > 0.0 { "posterior" } else { "anterior" }
    } else if v[2] > 0.0 {
        "head (superior)"
    } else {
        "feet (inferior)"
    }
}

/// Opis orientacji obrazu z kierunków osi (x w prawo, y w dół).
fn orientation_text(xdir: [f64; 3], ydir: [f64; 3]) -> String {
    let neg = |v: [f64; 3]| [-v[0], -v[1], -v[2]];
    format!(
        "Top of image = {}, bottom = {}, image left = {}, image right = {}.",
        side_name(neg(ydir)),
        side_name(ydir),
        side_name(neg(xdir)),
        side_name(xdir)
    )
}

/// Orientacja obrazu serii albo ostrzeżenie, gdy plik jej nie podaje.
fn series_orientation_text(se: &Series) -> String {
    match se.orientation {
        Some(o) => orientation_text([o[0], o[1], o[2]], [o[3], o[4], o[5]]),
        None => "The file has no orientation data: do not assume which side of the body is which.".into(),
    }
}

/// Po której stronie środka serii leży przekrój, np. dla strzałkowych: w stronę prawą czy lewą.
fn slice_side_text(se: &Series, idx: usize) -> Option<String> {
    let n = library::normal(se.orientation.as_ref()?);
    let z = se.slice_offsets().filter(|z| z.len() > 1)?;
    let mid = z.len() / 2;
    let d = z[idx] - z[mid];
    let towards = |d: f64| side_name(if d >= 0.0 { n } else { [-n[0], -n[1], -n[2]] });
    let place = if idx == mid {
        "This is the middle slice of the series.".to_string()
    } else {
        format!("This slice is {:.1} mm towards {} from the middle slice of the series ({}).", d.abs(), towards(d), mid + 1)
    };
    Some(format!(
        "{place} Slice numbers increase towards {}. The middle slice is not necessarily the anatomical midline.",
        slice_direction(se)
    ))
}

/// Strona ciała, w którą rosną numery przekrojów.
fn slice_direction(se: &Series) -> &'static str {
    match (se.orientation, se.slice_offsets()) {
        (Some(o), Some(z)) if z.len() > 1 => {
            let n = library::normal(&o);
            side_name(if z[z.len() - 1] >= z[0] { n } else { [-n[0], -n[1], -n[2]] })
        }
        _ => "an unknown side",
    }
}

/// Wzór przeliczenia punktu (u, v) na obrazie PNG na piksele oryginału.
fn png_coords_text(region: [u32; 4], png: (u32, u32), spacing: Option<(f64, f64)>) -> String {
    let [x, y, w, h] = region;
    let (fx, fy) = (w as f64 / png.0 as f64, h as f64 / png.1 as f64);
    let mut s = format!(
        "PNG {}x{} px; PNG point (u, v) is original pixel x = {x} + u*{fx:.4}, y = {y} + v*{fy:.4}.",
        png.0, png.1
    );
    if let Some((sr, sc)) = spacing {
        let _ = write!(s, " One PNG pixel = {:.3} mm across, {:.3} mm down.", fx * sc, fy * sr);
    }
    s
}

/// Punkt obrazu (piksele, lewy górny róg = 0,0) w układzie pacjenta (LPS, mm).
fn to_patient(se: &Series, idx: usize, x: f64, y: f64) -> Option<[f64; 3]> {
    let (o, p, (sr, sc)) = (se.orientation?, se.slices[idx].position?, se.pixel_spacing?);
    // położenie w DICOM to środek pierwszego piksela, czyli punkt (0,5; 0,5)
    let (a, b) = ((x - 0.5) * sc, (y - 0.5) * sr);
    Some([0, 1, 2].map(|i| p[i] + a * o[i] + b * o[i + 3]))
}

/// Najbliższy przekrój serii i piksel dla punktu w układzie pacjenta: (indeks, x, y, odległość od przekroju w mm).
fn from_patient(se: &Series, p: [f64; 3]) -> Option<(usize, f64, f64, f64)> {
    let (o, (sr, sc)) = (se.orientation?, se.pixel_spacing?);
    let n = library::normal(&o);
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let z = se.slice_offsets()?;
    let (idx, dist) = z
        .iter()
        .enumerate()
        .map(|(i, v)| (i, (dot(p, n) - v).abs()))
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    let q = se.slices[idx].position?;
    let d = [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
    let x = dot(d, [o[0], o[1], o[2]]) / sc + 0.5;
    let y = dot(d, [o[3], o[4], o[5]]) / sr + 0.5;
    Some((idx, x, y, dist))
}

/// Czy serie mają wspólny układ współrzędnych pacjenta (gdy pliki go nie podają – czy to jedno badanie).
fn same_frame(a: (&Study, &Series), b: (&Study, &Series)) -> bool {
    let (fa, fb) = (&a.1.frame_of_reference, &b.1.frame_of_reference);
    if fa.is_empty() || fb.is_empty() { a.0.uid == b.0.uid } else { fa == fb }
}

impl MriServer {
    /// Folder startowy jest przeglądany w tle, żeby serwer od razu odpowiadał aplikacji
    /// (duży folder albo dysk w chmurze potrafi zająć minuty). Musi działać wewnątrz tokio.
    pub fn new(folder: Option<PathBuf>, anonymize: bool) -> Self {
        let lib = Arc::new(RwLock::new(Library::default()));
        let folder_note = Arc::new(RwLock::new("No folder has been opened yet.".to_string()));
        let (tx, ready) = tokio::sync::watch::channel(folder.is_none());
        if let Some(f) = folder {
            let (lib, note) = (lib.clone(), folder_note.clone());
            tokio::task::spawn_blocking(move || {
                *note.write().unwrap() = match folder_problem(&f) {
                    Some(p) => format!("The folder set in the server configuration could not be opened: {p}."),
                    None => {
                        *lib.write().unwrap() = library::scan(&f, None);
                        "Opened: the folder set in the server configuration.".into()
                    }
                };
                let _ = tx.send(true);
            });
        }
        Self {
            lib,
            folder_note,
            ready,
            cache: Arc::new(FrameCache::new(1_500_000_000)),
            anonymize,
            tool_router: Self::tool_router(),
        }
    }

    /// Czeka na koniec przeglądania folderu startowego.
    async fn wait_ready(&self) {
        // błąd oznacza przerwane zadanie – wtedy po prostu nie ma otwartych badań
        let _ = self.ready.clone().wait_for(|r| *r).await;
    }

    /// Tekst z pliku (opis serii itp.) bez nazwiska i identyfikatora pacjenta, gdy dane są ukryte.
    fn clean(&self, st: &Study, s: &str) -> String {
        if !self.anonymize {
            return s.to_string();
        }
        Secrets::new([st.patient_name.as_str(), &st.patient_id, &st.birth_date]).redact(s)
    }

    /// Badanie i seria o podanym numerze; opisy są już bez danych pacjenta, gdy mają być ukryte.
    async fn series(&self, id: usize) -> Result<(Study, Series), McpError> {
        self.wait_ready().await;
        let lib = self.lib.read().unwrap();
        if lib.studies.is_empty() {
            return Err(err(format!("No images are open. {} Call open_folder.", self.folder_note.read().unwrap())));
        }
        lib.series_by_id(id)
            .map(|(st, se)| (st.clone(), self.clean_series(st, se)))
            .ok_or_else(|| err(format!("No series with id {id}. Call list_series.")))
    }

    fn clean_series(&self, st: &Study, se: &Series) -> Series {
        let mut se = se.clone();
        for s in [
            &mut se.description,
            &mut se.body_part,
            &mut se.sequence.sequence_name,
            &mut se.sequence.contrast_agent,
            &mut se.sequence.protocol_name,
        ] {
            *s = self.clean(st, s);
        }
        se
    }

    async fn load(&self, slice: &library::Slice) -> Result<Arc<Frame>, McpError> {
        let (cache, slice) = (self.cache.clone(), slice.clone());
        tokio::task::spawn_blocking(move || cache.get(&slice)).await.map_err(err)?.map_err(|e| self.load_err(e))
    }

    /// W trybie anonimowym odmawia wysłania pikseli serii, które mogą mieć wpisane dane pacjenta.
    fn check_viewable(&self, se: &Series) -> Result<(), McpError> {
        if self.anonymize && se.may_have_burned_in_text {
            return Err(err(format!(
                "Series {} may have patient data burned into the pixels (screen capture, scanned document or \
annotated image), so its images are not shared while patient data is hidden. The user can view it in the \
MRI viewer window, or restart the server with --show-patient.",
                se.id
            )));
        }
        Ok(())
    }

    /// Błąd odczytu pliku; w trybie anonimowym bez ścieżek (nazwy folderów mogą zawierać nazwisko).
    fn load_err(&self, e: anyhow::Error) -> McpError {
        if !self.anonymize {
            return err(e);
        }
        let cause = e.root_cause().to_string();
        if cause.contains('/') || cause.contains('\\') {
            err("Cannot read the image file (unreadable, truncated or unsupported format).")
        } else {
            err(format!("Cannot read the image file: {cause}"))
        }
    }

    fn slice_index(series: &Series, slice: Option<usize>) -> Result<usize, McpError> {
        let n = series.slices.len();
        match slice {
            None => Ok(n / 2),
            Some(s) if s >= 1 && s <= n => Ok(s - 1),
            Some(s) => Err(err(format!("Slice {s} out of range 1..={n}"))),
        }
    }

    fn describe_series(&self, se: &Series) -> String {
        let q = &se.sequence;
        let mut s = format!(
            "[series_id {}] #{} \"{}\" | {} | plane: {} | {} slices | {}x{} px",
            se.id,
            se.number.map(|n| n.to_string()).unwrap_or("?".into()),
            se.description,
            se.modality,
            se.plane.en(),
            se.slices.len(),
            se.columns,
            se.rows
        );
        if let Some((r, c)) = se.pixel_spacing {
            let _ = write!(s, " | pixel {:.3}x{:.3} mm", c, r);
        }
        let _ = write!(
            s,
            " | thickness {} | slice gap {}",
            fmt_opt(se.slice_thickness, " mm"),
            fmt_opt(se.slice_gap(), " mm")
        );
        if let Some((a, b)) = se.uneven_gaps() {
            let _ = write!(s, " (UNEVEN: {a:.1} to {b:.1} mm, some slices may be missing)");
        }
        let mut seq = Vec::new();
        if q.repetition_time.is_some() {
            seq.push(format!("TR {}", fmt_opt(q.repetition_time, " ms")));
        }
        if q.echo_time.is_some() {
            seq.push(format!("TE {}", fmt_opt(q.echo_time, " ms")));
        }
        if q.inversion_time.is_some() {
            seq.push(format!("TI {}", fmt_opt(q.inversion_time, " ms")));
        }
        if q.flip_angle.is_some() {
            seq.push(format!("flip {}", fmt_opt(q.flip_angle, "°")));
        }
        if !q.scanning_sequence.is_empty() {
            seq.push(format!("seq {}", q.scanning_sequence));
        }
        if !q.sequence_name.is_empty() {
            seq.push(format!("name {}", q.sequence_name));
        }
        if !q.contrast_agent.is_empty() {
            // część aparatów wpisuje tu samo „y” albo „y y”
            let yes = q.contrast_agent.split_whitespace().all(|w| w.eq_ignore_ascii_case("y") || w.eq_ignore_ascii_case("yes"));
            seq.push(format!("contrast: {}", if yes { "yes" } else { &q.contrast_agent }));
        }
        if !q.image_type.is_empty() {
            seq.push(format!("type {}", q.image_type));
        }
        if !seq.is_empty() {
            let _ = write!(s, " | {}", seq.join(", "));
        }
        if se.may_have_burned_in_text {
            s.push_str(if self.anonymize {
                " | [hidden: may contain burned-in patient data; images not available]"
            } else {
                " | note: may contain burned-in text (screen capture or annotated image)"
            });
        }
        s
    }

    fn render_frame_png(
        frame: &Frame,
        spacing: Option<(f64, f64)>,
        w: &WindowArgs,
        size: u32,
        region: Option<[u32; 4]>,
        // obraz z pliku (a nie rekonstrukcja) – można podać przelicznik na piksele do pomiarów
        native: bool,
    ) -> Result<(Vec<u8>, String), McpError> {
        let (c, ww, inv) = pick_window(frame, w);
        let cropped = region.map(|r| imaging::crop(frame, r).ok_or_else(|| err("region is outside the image"))).transpose()?;
        let (frame, area) = match &cropped {
            Some((f, r)) => (f, *r),
            None => (frame, [0, 0, frame.width, frame.height]),
        };
        let gray = imaging::render_gray8(frame, c, ww, inv);
        let (gw, gh) = (frame.width, frame.height);
        let mut note = String::new();
        if region.is_some() {
            let [x, y, w, h] = area;
            let _ = write!(note, " Cropped to x={x}..{}, y={y}..{}.", x + w, y + h);
        }
        let (tw, th) = imaging::target_size(gw, gh, spacing, size.clamp(64, 2048));
        if native {
            let _ = write!(note, " {}", png_coords_text(area, (tw, th), spacing));
        }
        let scaled = imaging::resize_gray(&gray, gw, gh, tw, th);
        let png = imaging::encode_png_gray(&scaled, tw, th).map_err(err)?;
        Ok((
            png,
            format!("Window center {}, width {}{}.{note}", fmt_val(c), fmt_val(ww), if inv { ", inverted" } else { "" }),
        ))
    }
}

#[tool_router]
impl MriServer {
    #[tool(description = "Open (scan) a folder with DICOM files, e.g. a copied MRI CD. Replaces the currently open folder.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn open_folder(&self, Parameters(a): Parameters<OpenFolderArgs>) -> Result<CallToolResult, McpError> {
        self.wait_ready().await;
        let path = expand_path(a.path.trim(), home_dir())?;
        let problem = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || folder_problem(&path)).await.map_err(err)?
        };
        if let Some(p) = problem {
            return Err(err(format!("Cannot open {}: {p}. The previously open folder stays open.", a.path)));
        }
        let lib = tokio::task::spawn_blocking(move || library::scan(&path, None))
            .await
            .map_err(err)?;
        let msg = format!(
            "Opened {}: {} studies, {} series ({} non-image files skipped).",
            a.path,
            lib.studies.len(),
            lib.series_count(),
            lib.skipped_files
        );
        *self.lib.write().unwrap() = lib;
        *self.folder_note.write().unwrap() = "Opened: a folder chosen with open_folder.".into();
        self.cache.clear();
        Ok(CallToolResult::success(vec![ContentBlock::text(msg)]))
    }

    #[tool(description = "List all studies and series in the open folder, with acquisition parameters (plane, slice count, thickness, TR/TE etc.). Call this first.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn list_series(&self, Parameters(a): Parameters<ListArgs>) -> Result<CallToolResult, McpError> {
        self.wait_ready().await;
        let lib = self.lib.read().unwrap();
        let note = self.folder_note.read().unwrap().clone();
        // ścieżka folderu często zawiera nazwisko pacjenta albo nazwę konta
        let place = if self.anonymize || lib.root.as_os_str().is_empty() {
            note
        } else {
            format!("{note} Folder: {}", lib.root.display())
        };
        if lib.studies.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "No images found. {place} Use open_folder with a path to the DICOM folder."
            ))]));
        }
        let plane = a.plane.as_deref().map(|p| p.trim().to_lowercase()).map(|p| if p == "transverse" { "axial".into() } else { p });
        if let Some(p) = &plane {
            if !["axial", "coronal", "sagittal", "oblique"].contains(&p.as_str()) {
                return Err(err(format!("Unknown plane '{p}'")));
            }
        }
        if a.study.is_some_and(|n| n < 1 || n > lib.studies.len()) {
            return Err(err(format!("There are {} studies; study must be 1..={0}", lib.studies.len())));
        }
        let mut out = format!(
            "{place}\n{} studies, {} series. Use series_id in other tools; # is the scanner's own number and may repeat.\n",
            lib.studies.len(),
            lib.series_count()
        );
        for (i, st) in lib.studies.iter().enumerate() {
            if a.study.is_some_and(|n| n != i + 1) {
                continue;
            }
            let _ = writeln!(
                out,
                "\nSTUDY {} from {} \"{}\" | patient: {} | sex {} | age {} | institution: {}",
                i + 1,
                fmt_date(&st.date),
                self.clean(st, &st.description),
                if self.anonymize { "[hidden]".to_string() } else { format!("{} (born {})", st.patient_name, fmt_date(&st.birth_date)) },
                if st.sex.is_empty() { "?" } else { &st.sex },
                if st.age.is_empty() { "?" } else { &st.age },
                if self.anonymize { "[hidden]" } else { &st.institution },
            );
            let mut localizers = Vec::new();
            for se in st.series.iter().filter(|se| plane.as_deref().is_none_or(|p| se.plane.en() == p)) {
                if se.is_localizer() && !a.include_localizers.unwrap_or(false) {
                    localizers.push(se.id.to_string());
                } else {
                    let _ = writeln!(out, "  {}", self.describe_series(&self.clean_series(st, se)));
                }
            }
            if !localizers.is_empty() {
                let _ = writeln!(out, "  Localizers, not described (include_localizers shows them): series_id {}", localizers.join(", "));
            }
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(description = "Render one slice of a series as a PNG image. Optionally set window center/width, invert, or crop to a region (in original pixel coordinates) to zoom in. With save_path the PNG is also saved to a file.", annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false))]
    async fn view_slice(&self, Parameters(a): Parameters<ViewSliceArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        self.check_viewable(&se)?;
        let idx = Self::slice_index(&se, a.slice)?;
        let frame = self.load(&se.slices[idx]).await?;
        let (png, wnote) =
            Self::render_frame_png(&frame, se.pixel_spacing, &a.window, a.size.unwrap_or(768), a.region, true)?;
        let s = &se.slices[idx];
        let mut info = format!(
            "Series {} \"{}\" ({}), slice {}/{}. Original size {}x{} px.",
            se.id,
            se.description,
            se.plane.en(),
            idx + 1,
            se.slices.len(),
            frame.width,
            frame.height
        );
        // inne przeglądarki numerują obrazy według InstanceNumber
        if let Some(n) = s.instance_number {
            let _ = write!(info, " Scanner image number (InstanceNumber) {n}.");
        }
        if let Some(l) = s.slice_location {
            let _ = write!(info, " Slice location {l:.1} mm.");
        }
        if let Some(p) = s.position {
            let _ = write!(info, " Position (LPS) {:.1}, {:.1}, {:.1} mm.", p[0], p[1], p[2]);
        }
        let _ = write!(info, " {}", series_orientation_text(&se));
        if let Some(t) = slice_side_text(&se, idx) {
            let _ = write!(info, " {t}");
        }
        let _ = write!(info, " Pixel value range {}..{}. {wnote}", fmt_val(frame.min), fmt_val(frame.max));
        image_result(info, png, &a.output).await
    }

    #[tool(description = "Render a grid (montage) of slices from a series in one PNG (evenly spaced, or exactly the ones you list, optionally cropped to the same region), each tile labelled with its 1-based slice number in the top-left corner. Best way to get an overview. With save_path the PNG is also saved to a file.", annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false))]
    async fn view_montage(&self, Parameters(a): Parameters<MontageArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        self.check_viewable(&se)?;
        let n = se.slices.len();
        let idxs: Vec<usize> = if let Some(list) = &a.slices {
            if list.is_empty() || list.len() > 49 {
                return Err(err("slices must have 1 to 49 numbers"));
            }
            list.iter().map(|&s| Self::slice_index(&se, Some(s))).collect::<Result<_, _>>()?
        } else {
            let first = a.first.unwrap_or(1).clamp(1, n) - 1;
            let last = a.last.unwrap_or(n).clamp(1, n) - 1;
            if last < first {
                return Err(err("last must be >= first"));
            }
            let span = last - first + 1;
            let count = a.count.unwrap_or(16).clamp(1, 49).min(span);
            if count == 1 {
                vec![first + span / 2]
            } else {
                let mut v: Vec<usize> = (0..count)
                    .map(|i| first + ((i as f64) * (span - 1) as f64 / (count - 1) as f64).round() as usize)
                    .collect();
                v.dedup();
                v
            }
        };
        let tile = a.tile.unwrap_or(256).clamp(64, 512);
        let cols = (idxs.len() as f64).sqrt().ceil() as u32;
        let rows = (idxs.len() as u32).div_ceil(cols);
        let cache = self.cache.clone();
        let slices: Vec<_> = idxs.iter().map(|&i| se.slices[i].clone()).collect();
        let frames = tokio::task::spawn_blocking(move || {
            slices.par_iter().map(|s| cache.get(s)).collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(err)?
        .map_err(|e| self.load_err(e))?;
        // wspólne okno dla wszystkich kafelków (ze środkowego przekroju), chyba że podano
        let mid = &frames[frames.len() / 2];
        let (c, ww, inv) = pick_window(mid, &a.window);
        let mut cropped = Vec::new();
        let mut area = [0, 0, mid.width, mid.height];
        if let Some(r) = a.region {
            for f in &frames {
                let (c, got) = imaging::crop(f, r).ok_or_else(|| err("region is outside the image"))?;
                area = got;
                cropped.push(c);
            }
        }
        let shown: Vec<&Frame> = if cropped.is_empty() { frames.iter().map(|f| f.as_ref()).collect() } else { cropped.iter().collect() };
        let pairs: Vec<(&Frame, usize)> = shown.into_iter().zip(idxs.iter().map(|i| i + 1)).collect();
        let (tw, th) = imaging::target_size(area[2], area[3], se.pixel_spacing, tile);
        let (canvas, canvas_w, canvas_h) = imaging::render_montage(&pairs, (c, ww), inv, se.pixel_spacing, tile, cols);
        let png = imaging::encode_png_gray(&canvas, canvas_w, canvas_h).map_err(err)?;
        let info = format!(
            "Series {} \"{}\" ({}), {} of {} slices: {}. Grid {}x{}, read left-to-right, top-to-bottom. Window center {}, width {}. {} \
In each tile, with (u, v) counted from the corner of the image inside the tile: {} Tiles start every {} px and the image is centred in its {tile} px tile. \
Slice numbers increase towards {}.",
            se.id,
            se.description,
            se.plane.en(),
            idxs.len(),
            n,
            idxs.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(", "),
            cols,
            rows,
            fmt_val(c),
            fmt_val(ww),
            series_orientation_text(&se),
            png_coords_text(area, (tw, th), se.pixel_spacing),
            tile + 4,
            slice_direction(&se)
        );
        image_result(info, png, &a.output).await
    }

    #[tool(description = "Detailed info about a series: acquisition parameters, available reconstruction planes, slice range and direction.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn series_details(&self, Parameters(a): Parameters<SeriesArgs>) -> Result<CallToolResult, McpError> {
        let (st, se) = self.series(a.series_id).await?;
        let mut out = format!("Study {} \"{}\"\n{}\n", fmt_date(&st.date), self.clean(&st, &st.description), self.describe_series(&se));
        let q = &se.sequence;
        let _ = writeln!(
            out,
            "Protocol: {} | body part: {} | field strength: {} | series date/time: {} {}",
            // nazwa protokołu bywa skrótem placówki
            if self.anonymize { "[hidden]" } else { &q.protocol_name },
            se.body_part,
            fmt_opt(q.magnetic_field_strength, " T"),
            fmt_date(&se.series_date),
            se.series_time
        );
        if let Some(o) = se.orientation {
            let _ = writeln!(out, "Image orientation (row dir, col dir): {:?}. {}", o, series_orientation_text(&se));
        }
        let planes = mpr::available_planes(&se);
        if !planes.is_empty() {
            let _ = writeln!(
                out,
                "Reconstruction (view_reformat) possible in: {}",
                planes.iter().map(|p| p.en()).collect::<Vec<_>>().join(", ")
            );
        }
        let line = |i: usize| {
            let s = &se.slices[i];
            format!(
                "  {}: {}{}{}\n",
                i + 1,
                s.instance_number.map(|n| format!("image number {n} ")).unwrap_or_default(),
                s.slice_location.map(|l| format!("loc {l:.1} ")).unwrap_or_default(),
                s.position.map(|p| format!("({:.1}, {:.1}, {:.1})", p[0], p[1], p[2])).unwrap_or_default()
            )
        };
        let n = se.slices.len();
        let _ = writeln!(out, "Slice numbers increase towards {}.", slice_direction(&se));
        if a.all_positions.unwrap_or(false) || n <= 4 {
            out.push_str("Slices (number: scanner image number, location, position LPS mm):\n");
            (0..n).for_each(|i| out.push_str(&line(i)));
        } else {
            let _ = writeln!(out, "First and last of {n} slices (all_positions lists every one):");
            out.push_str(&line(0));
            out.push_str(&line(n - 1));
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(description = "Show the DICOM header (tags) of one slice as text. Patient-identifying fields are hidden by default.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn dicom_tags(&self, Parameters(a): Parameters<TagsArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        let idx = Self::slice_index(&se, Some(a.slice.unwrap_or(1)))?;
        let txt = imaging::dump_tags(&se.slices[idx].path, self.anonymize).map_err(|e| self.load_err(e))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(txt)]))
    }

    #[tool(description = "Pixel value statistics (mean, median, standard deviation, min, max) inside one or more rectangles or ellipses of a slice, in original pixel coordinates; with several regions also the ratio to the first one. Note: MRI signal intensities are relative, not calibrated units.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn region_stats(&self, Parameters(a): Parameters<RegionArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        self.check_viewable(&se)?;
        let idx = Self::slice_index(&se, Some(a.slice))?;
        if a.regions.is_empty() || a.regions.len() > 50 {
            return Err(err("regions must have 1 to 50 items"));
        }
        let frame = self.load(&se.slices[idx]).await?;
        let mut out = String::from("Relative signal units, approximate. SD divides by n.\n");
        let mut reference = None;
        for (i, r) in a.regions.iter().enumerate() {
            let name = r.label.clone().unwrap_or_else(|| format!("region {}", i + 1));
            let ellipse = r.ellipse.unwrap_or(false);
            let Some(st) = imaging::region_stats(&frame, r.x, r.y, r.width, r.height, ellipse) else {
                return Err(err(format!("{name}: outside the image, empty, or a colour image")));
            };
            let area = se.pixel_spacing.map(|(r, c)| format!(", area {:.1} mm²", st.count as f64 * r * c)).unwrap_or_default();
            let _ = write!(
                out,
                "{name} ({}): {} pixels{area}: mean {}, median {}, SD {}, min {}, max {}",
                if ellipse { "ellipse" } else { "rectangle" },
                st.count,
                fmt_val(st.mean as f32),
                fmt_val(st.median as f32),
                fmt_val(st.sd as f32),
                fmt_val(st.min),
                fmt_val(st.max)
            );
            match reference {
                None => reference = Some((name, st.mean)),
                Some((ref n, m)) if m != 0.0 => {
                    let _ = write!(out, ", mean ratio to {n}: {:.3}", st.mean / m);
                }
                _ => {}
            }
            out.push('\n');
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(
        description = "Find the same place in other series: takes a point in one slice and returns the nearest slice and pixel in the other series of the same study session, using the scanner's coordinates. It does not correct for patient movement between series, so check the result against visible anatomy.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn map_point(&self, Parameters(a): Parameters<MapPointArgs>) -> Result<CallToolResult, McpError> {
        let src = self.series(a.series_id).await?;
        let idx = Self::slice_index(&src.1, Some(a.slice))?;
        let p = to_patient(&src.1, idx, a.x, a.y)
            .ok_or_else(|| err("This series has no position, orientation or pixel spacing, so the point cannot be located"))?;
        let targets: Vec<(Study, Series)> = match &a.target_series_ids {
            Some(ids) => {
                let mut v = Vec::new();
                for &id in ids {
                    v.push(self.series(id).await?);
                }
                v
            }
            None => {
                let lib = self.lib.read().unwrap();
                lib.all_series()
                    .filter(|t| t.1.id != a.series_id && same_frame((&src.0, &src.1), *t))
                    .map(|(st, se)| (st.clone(), self.clean_series(st, se)))
                    .collect()
            }
        };
        let mut out = format!("Point in patient coordinates (LPS): {:.1}, {:.1}, {:.1} mm.\n", p[0], p[1], p[2]);
        if targets.is_empty() {
            out.push_str("No other series shares this coordinate system.\n");
        }
        for t in &targets {
            let se = &t.1;
            let _ = write!(out, "[series_id {}] \"{}\" ({}): ", se.id, se.description, se.plane.en());
            if !same_frame((&src.0, &src.1), (&t.0, se)) {
                out.push_str("different coordinate system (other session), positions cannot be compared\n");
                continue;
            }
            let Some((i, x, y, dist)) = from_patient(se, p) else {
                out.push_str("no position data\n");
                continue;
            };
            let reach = se.slice_gap().unwrap_or(0.0).max(se.slice_thickness.unwrap_or(0.0)) / 2.0 + 0.05;
            let inside = x >= 0.0 && y >= 0.0 && x <= se.columns as f64 && y <= se.rows as f64;
            if dist > reach || !inside {
                let _ = writeln!(out, "not covered (nearest slice {} is {dist:.1} mm away{})", i + 1, if inside { "" } else { ", point outside its image" });
            } else {
                let _ = writeln!(out, "slice {}, x {x:.1}, y {y:.1} ({dist:.1} mm from the slice centre)", i + 1);
            }
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(
        description = "Make an anonymous copy of the DICOM files in a new folder, e.g. for analysis outside this program. Only technical fields are copied: names, ids, institution, comments, private fields and serial numbers are left out, identifiers are replaced and dates shifted. Series that may have patient data written into the image are skipped. The original files are not changed.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn export_anonymized(&self, Parameters(a): Parameters<AnonymizeArgs>) -> Result<CallToolResult, McpError> {
        self.wait_ready().await;
        let dst = expand_path(a.folder.trim(), home_dir())?;
        let (root, list) = {
            let lib = self.lib.read().unwrap();
            if let Some(id) = a.series_ids.iter().flatten().find(|id| lib.series_by_id(**id).is_none()) {
                return Err(err(format!("No series with id {id}. Call list_series.")));
            }
            let list: Vec<(Study, Series)> = lib
                .all_series()
                .filter(|(_, se)| a.series_ids.as_ref().is_none_or(|ids| ids.contains(&se.id)))
                .map(|(st, se)| (st.clone(), se.clone()))
                .collect();
            (lib.root.clone(), list)
        };
        if list.is_empty() {
            return Err(err("No series to copy. Call list_series."));
        }
        let keep = a.keep_dates.unwrap_or(false);
        let target = dst.clone();
        let sum = tokio::task::spawn_blocking(move || {
            let refs: Vec<(&Study, &Series)> = list.iter().map(|(st, se)| (st, se)).collect();
            anonymize::export(&root, &refs, &target, keep, &|_| {})
        })
        .await
        .map_err(err)?
        .map_err(|e| err(format!("Anonymous copy failed: {e:#}")))?;
        let mut out = format!("Saved {} anonymous files to {}. ", sum.files, dst.display());
        out.push_str(if keep { "Dates are real.\n" } else { "Dates are shifted, intervals between studies are kept.\n" });
        if sum.failed > 0 {
            let _ = writeln!(out, "{} files could not be read and were left out.", sum.failed);
        }
        if !sum.skipped_series.is_empty() {
            let _ = writeln!(out, "Skipped, may have patient data in the image: series_id {:?}", sum.skipped_series);
        }
        for (id, dir) in &sum.series {
            let _ = writeln!(out, "series_id {id}: {dir}");
        }
        out.push_str("Text drawn into images cannot be detected with certainty: look through the copy before sharing it.");
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(description = "Measure the approximate distance in millimetres between two points (original pixel coordinates) in an image of a series, using its pixel spacing. Accuracy is limited by pixel size and slice thickness.", annotations(read_only_hint = true, open_world_hint = false))]
    async fn measure_distance(&self, Parameters(a): Parameters<DistanceArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        let Some((sr, sc)) = se.pixel_spacing else {
            return Err(err("This series has no pixel spacing; distance in mm unknown"));
        };
        let dx = (a.x2 - a.x1) * sc;
        let dy = (a.y2 - a.y1) * sr;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Distance: {:.1} mm (dx {:.1} mm, dy {:.1} mm). Accuracy limited by pixel size {:.2}x{:.2} mm.",
            (dx * dx + dy * dy).sqrt(),
            dx.abs(),
            dy.abs(),
            sc,
            sr
        ))]))
    }

    #[tool(description = "Reconstruct an image in another plane (multiplanar reformat) from a stack of parallel slices, e.g. a coronal view from an axial series. Quality depends on slice spacing: thick slices give blurry/stair-step reformats. With save_path the PNG is also saved to a file.", annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false))]
    async fn view_reformat(&self, Parameters(a): Parameters<ReformatArgs>) -> Result<CallToolResult, McpError> {
        let (_st, se) = self.series(a.series_id).await?;
        self.check_viewable(&se)?;
        let plane = match a.plane.to_lowercase().as_str() {
            "axial" | "transverse" => Plane::Axial,
            "coronal" => Plane::Coronal,
            "sagittal" => Plane::Sagittal,
            other => return Err(err(format!("Unknown plane '{other}'"))),
        };
        let cache = self.cache.clone();
        let slices = se.slices.clone();
        let frames = tokio::task::spawn_blocking(move || {
            slices.par_iter().map(|s| cache.get(s)).collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(err)?
        .map_err(|e| self.load_err(e))?;
        let rf = mpr::reformat(&se, &frames, plane, a.position.map(|p| p.saturating_sub(1))).map_err(err)?;
        let (png, wnote) = Self::render_frame_png(&rf.frame, Some(rf.spacing), &a.window, a.size.unwrap_or(768), None, false)?;
        let pos = a.position.unwrap_or(rf.positions / 2 + 1).clamp(1, rf.positions);
        let mut info = format!(
            "Reformat of series {} into {} plane, position {}/{}. {} Pixel spacing {:.2} mm (vertical) x {:.2} mm (horizontal). {}",
            se.id,
            rf.plane.en(),
            pos,
            rf.positions,
            orientation_text(rf.xdir, rf.ydir),
            rf.spacing.0,
            rf.spacing.1,
            wnote
        );
        if rf.missing > 0 {
            let _ = write!(
                info,
                " WARNING: slices are unevenly spaced; {} missing slice positions are left blank, so nothing can be said about those places.",
                rf.missing
            );
        }
        info.push_str(" measure_distance and region_stats work on original slices, not on this image.");
        image_result(info, png, &a.output).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MriServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mri-viewer", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

pub fn run(folder: Option<PathBuf>, anonymize: bool) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let server = MriServer::new(folder, anonymize);
        let service = server.serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_values_are_formatted_readably() {
        assert_eq!(fmt_val(1500.0), "1500");
        assert_eq!(fmt_val(12.5), "12.5");
        assert_eq!(fmt_val(0.0015), "0.0015");
        assert_eq!(fmt_val(0.0), "0");
    }

    #[test]
    fn small_window_width_is_kept() {
        let frame = Frame {
            width: 1,
            height: 1,
            pixels: imaging::Pixels::Gray(vec![0.0]),
            dicom_window: Some((0.0015, 0.003)),
            dicom_windows: Vec::new(),
            auto_window: (0.0015, 0.003),
            min: 0.0,
            max: 0.003,
            inverted: false,
        };
        let w = WindowArgs { window_center: None, window_width: Some(0.001), invert: None };
        let (_, ww, _) = pick_window(&frame, &w);
        assert!((ww - 0.001).abs() < 1e-9);
    }

    #[test]
    fn axial_orientation_text() {
        let t = orientation_text([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        assert_eq!(
            t,
            "Top of image = anterior, bottom = posterior, image left = patient right, image right = patient left."
        );
    }
    #[test]
    fn save_path_is_resolved() {
        let home = std::env::temp_dir().join("mri-viewer-home");
        let abs = std::env::temp_dir().join("x").join("slice");
        let p = resolve_save_path(abs.to_str().unwrap(), None).unwrap();
        assert_eq!(p, abs.with_extension("png"));
        let p = resolve_save_path("~/Desktop/a.PNG", Some(home.clone())).unwrap();
        assert_eq!(p, home.join("Desktop").join("a.PNG"));
        assert!(resolve_save_path("relative/a.png", Some(home.clone())).is_err());
        assert!(resolve_save_path("~", Some(home.clone())).is_err());
        assert!(resolve_save_path("~/a.png", None).is_err());
        let jpg = std::env::temp_dir().join("a.jpg");
        assert!(resolve_save_path(jpg.to_str().unwrap(), None).is_err());
        let dir = std::env::temp_dir().join("dir").join("");
        assert!(resolve_save_path(dir.to_str().unwrap(), None).is_err());
    }

    #[test]
    fn image_is_saved_to_file() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = std::env::temp_dir().join(format!("mri-viewer-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("sub").join("img");
        let png = imaging::encode_png_gray(&[0, 128, 255, 64], 2, 2).unwrap();

        let out = OutputArgs { save_path: Some(target.to_str().unwrap().into()), return_image: Some(false) };
        let res = rt.block_on(image_result("info.".into(), png.clone(), &out)).unwrap();
        let saved = target.with_extension("png");
        assert_eq!(std::fs::read(&saved).unwrap(), png);
        assert_eq!(res.content.len(), 1, "image not returned when return_image=false");

        // istniejący plik nie jest nadpisywany
        std::fs::write(&saved, b"old").unwrap();
        let out = OutputArgs { save_path: Some(saved.to_str().unwrap().into()), return_image: None };
        assert!(rt.block_on(image_result("info.".into(), png.clone(), &out)).is_err());
        assert_eq!(std::fs::read(&saved).unwrap(), b"old");

        // domyślnie obraz wraca też w odpowiedzi
        let out = OutputArgs { save_path: Some(dir.join("b.png").to_str().unwrap().into()), return_image: None };
        let res = rt.block_on(image_result("info.".into(), png.clone(), &out)).unwrap();
        assert_eq!(res.content.len(), 2);

        let none = OutputArgs { save_path: None, return_image: Some(false) };
        assert!(rt.block_on(image_result("info.".into(), png, &none)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stack(o: [f64; 6], origin: [f64; 3], n: usize, gap: f64) -> Series {
        let nrm = library::normal(&o);
        Series {
            id: 1,
            uid: String::new(),
            number: None,
            description: String::new(),
            modality: "MR".into(),
            body_part: String::new(),
            plane: library::plane_of(Some(&o)),
            rows: 100,
            columns: 100,
            pixel_spacing: Some((0.5, 0.5)),
            slice_thickness: None,
            spacing_between_slices: None,
            orientation: Some(o),
            frame_of_reference: "1".into(),
            sequence: Default::default(),
            series_date: String::new(),
            series_time: String::new(),
            variant: String::new(),
            may_have_burned_in_text: false,
            slices: (0..n)
                .map(|k| library::Slice {
                    path: PathBuf::new(),
                    frame: 0,
                    instance_number: None,
                    position: Some([0, 1, 2].map(|i| origin[i] + nrm[i] * gap * k as f64)),
                    slice_location: None,
                })
                .collect(),
        }
    }

    #[test]
    fn point_is_found_in_another_plane() {
        let sag = stack([0.0, 1.0, 0.0, 0.0, 0.0, -1.0], [20.0, -25.0, 25.0], 11, 4.0); // x maleje: 20…-20
        let ax = stack([1.0, 0.0, 0.0, 0.0, 1.0, 0.0], [-25.0, -25.0, -20.0], 41, 1.0);
        // przekrój strzałkowy 3 (x = 12), piksel 30,5 × 40,5: y = -25 + 15, z = 25 - 20
        let p = to_patient(&sag, 2, 30.5, 40.5).unwrap();
        assert_eq!(p, [12.0, -10.0, 5.0]);
        let (idx, x, y, d) = from_patient(&ax, p).unwrap();
        assert_eq!((idx, x, y), (25, 74.5, 30.5));
        assert!(d < 1e-9);
        // i z powrotem do tego samego miejsca
        let (idx, x, y, _) = from_patient(&sag, to_patient(&ax, idx, x, y).unwrap()).unwrap();
        assert_eq!((idx, x, y), (2, 30.5, 40.5));
    }

    #[test]
    fn sagittal_slice_says_which_side() {
        let sag = stack([0.0, 1.0, 0.0, 0.0, 0.0, -1.0], [20.0, 0.0, 0.0], 11, 4.0);
        let t = slice_side_text(&sag, 0).unwrap();
        assert!(t.starts_with("This slice is 20.0 mm towards patient left from the middle slice"), "{t}");
        assert!(t.contains("Slice numbers increase towards patient right"), "{t}");
        assert!(slice_side_text(&sag, 10).unwrap().starts_with("This slice is 20.0 mm towards patient right"));
    }

    #[test]
    fn png_coordinates_formula() {
        let t = png_coords_text([10, 20, 100, 50], (400, 200), Some((1.0, 1.0)));
        assert!(t.contains("x = 10 + u*0.2500, y = 20 + v*0.2500"), "{t}");
        assert!(t.contains("0.250 mm across"), "{t}");
    }
}
