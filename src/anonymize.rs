//! Anonimowa kopia plików DICOM: do nowych plików trafiają tylko pola z listy dozwolonych.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use dicom_core::header::Header;
use dicom_core::value::{DataSetSequence, Value};
use dicom_core::{DataElement, PrimitiveValue, Tag, VR, dicom_value};
use dicom_dictionary_std::tags;
use dicom_object::mem::InMemElement;
use dicom_object::{DefaultDicomObject, FileMetaTableBuilder, InMemDicomObject, open_file};
use rayon::prelude::*;

use crate::imaging::{Secrets, is_shareable};
use crate::library::{self, Series, Study, text};

/// Wynik eksportu.
#[derive(Default, Debug)]
pub struct Summary {
    pub files: usize,
    /// (numer serii w bibliotece, folder względem miejsca zapisu)
    pub series: Vec<(usize, String)>,
    /// Serie pominięte, bo mogą mieć dane pacjenta wpisane w obraz.
    pub skipped_series: Vec<usize>,
    /// Pliki, których nie udało się odczytać.
    pub failed: usize,
}

/// Klucz jednego eksportu: zamienia identyfikatory i przesuwa daty zawsze tak samo,
/// ale inaczej w każdym eksporcie, więc wyniku nie da się powiązać z oryginałem.
struct Key {
    hash: [RandomState; 2],
    /// O ile dni wstecz; 0 = daty bez zmian.
    days: i64,
}

impl Key {
    fn new(keep_dates: bool) -> Self {
        let hash = [RandomState::new(), RandomState::new()];
        let days = if keep_dates { 0 } else { 30 + (hash[0].hash_one("days") % 3000) as i64 };
        Self { hash, days }
    }

    /// Nowy UID w postaci 2.25.<liczba 128-bitowa> (DICOM PS3.5, B.2).
    fn uid(&self, uid: &str) -> String {
        let [a, b] = [0, 1].map(|i| self.hash[i].hash_one(uid) as u128);
        format!("2.25.{}", (a << 64) | b)
    }

    /// Data RRRRMMDD (także z godziną po niej) przesunięta wstecz; nieczytelna daje pusty tekst.
    fn date(&self, s: &str) -> String {
        let s = s.trim();
        if self.days == 0 {
            return s.to_string();
        }
        let num = |r: std::ops::Range<usize>| s.get(r).and_then(|p| p.parse::<i64>().ok());
        match (num(0..4), num(4..6), num(6..8)) {
            (Some(y), Some(m @ 1..=12), Some(d @ 1..=31)) => {
                let (y, m, d) = civil_from_days(days_from_civil(y, m, d) - self.days);
                format!("{y:04}{m:02}{d:02}{}", &s[8..])
            }
            _ => String::new(),
        }
    }
}

// Zamiana daty na liczbę dni od 1970-01-01 i z powrotem (algorytm Howarda Hinnanta).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

/// Sekwencje z geometrią i parametrami obrazu (pliki wieloklatkowe, tablice jasności); inne są pomijane.
fn keep_sequence(tag: Tag) -> bool {
    matches!(tag.group(), 0x0018 | 0x0020 | 0x0028 | 0x5200)
}

fn clean_element(el: &InMemElement, key: &Key, secrets: &Secrets) -> Option<InMemElement> {
    let (tag, vr) = (el.tag(), el.vr());
    if tag.group() % 2 == 1 {
        return None;
    }
    let put = |s: String| Some(DataElement::new(tag, vr, PrimitiveValue::from(s)));
    let str_of = || el.to_str().map(|s| s.trim_end_matches(['\0', ' ']).to_string()).unwrap_or_default();
    // obraz, jego tablica położeń i palety barw
    if matches!(tag, tags::PIXEL_DATA | Tag(0x7FE0, 0x0001) | Tag(0x7FE0, 0x0002)) {
        return Some(el.clone());
    }
    if tag.group() == 0x0028 && vr == VR::OW {
        return Some(el.clone());
    }
    if matches!(tag, tags::SOP_INSTANCE_UID | tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID | tags::FRAME_OF_REFERENCE_UID) {
        let uid = str_of();
        return if uid.is_empty() { None } else { put(key.uid(&uid)) };
    }
    if let Value::Sequence(seq) = el.value() {
        if !keep_sequence(tag) {
            return None;
        }
        let items: Vec<InMemDicomObject> = seq
            .items()
            .iter()
            .map(|it| InMemDicomObject::from_element_iter(it.iter().filter_map(|e| clean_element(e, key, secrets))))
            .collect();
        return Some(DataElement::new(tag, VR::SQ, DataSetSequence::from(items)));
    }
    // wzrost i waga nie są potrzebne do oglądania, a razem z wiekiem zawężają krąg osób
    if !is_shareable(tag, vr) || matches!(tag, tags::PATIENT_SIZE | tags::PATIENT_WEIGHT) {
        return None;
    }
    match vr {
        VR::DA | VR::DT => put(key.date(&str_of())),
        // wiek powyżej 89 lat też może wskazywać osobę
        VR::AS => {
            let s = str_of();
            let years = s.strip_suffix('Y').and_then(|n| n.parse::<u32>().ok());
            put(if years.is_some_and(|y| y > 89) { "090Y".into() } else { s })
        }
        VR::LO | VR::SH => put(secrets.redact(&str_of())),
        _ => Some(el.clone()),
    }
}

/// Anonimowa kopia jednego obiektu. `patient` – numer porządkowy zamiast nazwiska.
fn clean_object(mut src: DefaultDicomObject, key: &Key, patient: usize) -> Result<DefaultDicomObject> {
    let ts = src.meta().transfer_syntax().trim_end_matches('\0').to_string();
    let secrets = Secrets::from_object(&src);
    let b = library::b_value(&src);
    // jedno kodowanie znaków niezależnie od pliku źródłowego
    src.convert_to_utf8();
    let mut out = InMemDicomObject::from_element_iter(src.iter().filter_map(|e| clean_element(e, key, &secrets)));
    let name = format!("ANON{patient}");
    out.put_str(tags::PATIENT_NAME, VR::PN, name.as_str());
    out.put_str(tags::PATIENT_ID, VR::LO, name.as_str());
    out.put_str(tags::PATIENT_IDENTITY_REMOVED, VR::CS, "YES");
    out.put_str(tags::DEIDENTIFICATION_METHOD, VR::LO, concat!("MRI Viewer ", env!("CARGO_PKG_VERSION"), " allowlist"));
    // wartość b bywa tylko w prywatnym polu producenta, które właśnie odpadło
    if let (Some(b), None) = (b, out.get(tags::DIFFUSION_B_VALUE)) {
        out.put(DataElement::new(tags::DIFFUSION_B_VALUE, VR::FD, dicom_value!(F64, b)));
    }
    let uid = out
        .get(tags::SOP_INSTANCE_UID)
        .and_then(|e| e.to_str().ok().map(|s| s.to_string()))
        .ok_or_else(|| anyhow!("no SOP Instance UID"))?;
    let class = text(&src, tags::SOP_CLASS_UID);
    let meta = FileMetaTableBuilder::new()
        .transfer_syntax(ts)
        .media_storage_sop_class_uid(class)
        .media_storage_sop_instance_uid(uid)
        .build()?;
    Ok(out.with_exact_meta(meta))
}

/// Sprawdza folder docelowy: musi być nowy albo pusty i leżeć poza folderem z badaniem.
fn prepare_target(dst: &Path, root: &Path) -> Result<()> {
    if !dst.is_absolute() {
        bail!(t!("anon.err.relative"));
    }
    if dst.exists() && (!dst.is_dir() || std::fs::read_dir(dst)?.next().is_some()) {
        bail!(t!("anon.err.not_empty"));
    }
    // przed utworzeniem: najbliższy istniejący folder nadrzędny, po rozwinięciu dowiązań
    let parent = dst.ancestors().find(|p| p.exists()).unwrap_or(dst).canonicalize()?;
    if root.canonicalize().is_ok_and(|r| parent.starts_with(r)) {
        bail!(t!("anon.err.inside_source"));
    }
    if dst.components().any(|c| c == std::path::Component::ParentDir) {
        bail!(t!("anon.err.relative"));
    }
    std::fs::create_dir_all(dst).context(t!("anon.err.create"))
}

/// Zapisuje anonimowe kopie podanych serii do nowego folderu `dst`.
/// Bez `keep_dates` wszystkie daty są przesunięte o tę samą liczbę dni, więc odstępy między badaniami zostają.
pub fn export(
    root: &Path,
    series: &[(&Study, &Series)],
    dst: &Path,
    keep_dates: bool,
    progress: &(dyn Fn(usize) + Sync),
) -> Result<Summary> {
    if series.iter().all(|(_, se)| se.may_have_burned_in_text) {
        bail!(t!("anon.err.nothing"));
    }
    prepare_target(dst, root)?;
    let key = Key::new(keep_dates);
    let mut sum = Summary::default();
    let mut studies: HashMap<&str, usize> = HashMap::new();
    let mut patients: HashMap<(&str, &str), usize> = HashMap::new();
    let mut jobs: Vec<(PathBuf, PathBuf, usize)> = Vec::new();
    for (st, se) in series {
        if se.may_have_burned_in_text {
            sum.skipped_series.push(se.id);
            continue;
        }
        let n = studies.len() + 1;
        let study = *studies.entry(&st.uid).or_insert(n);
        let n = patients.len() + 1;
        let patient = *patients.entry((&st.patient_id, &st.patient_name)).or_insert(n);
        let rel = format!("study{study}/series{:03}", se.id);
        let dir = dst.join(&rel);
        std::fs::create_dir_all(&dir).context(t!("anon.err.create"))?;
        sum.series.push((se.id, rel));
        // plik wieloklatkowy daje kilka obrazów, a kopiujemy go raz
        let mut seen = HashSet::new();
        for s in se.slices.iter().filter(|s| seen.insert(&s.path)).enumerate() {
            jobs.push((s.1.path.clone(), dir.join(format!("{:04}.dcm", s.0 + 1)), patient));
        }
    }
    let (done, failed) = (AtomicUsize::new(0), AtomicUsize::new(0));
    jobs.par_iter().try_for_each(|(src, target, patient)| -> Result<()> {
        // uszkodzony plik pomijamy i liczymy, a błąd zapisu (np. pełny dysk) przerywa całość
        match open_file(src).map_err(anyhow::Error::from).and_then(|o| clean_object(o, &key, *patient)) {
            Ok(obj) => obj.write_to_file(target).context(t!("anon.err.write"))?,
            Err(_) => {
                failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        progress(done.fetch_add(1, Ordering::Relaxed) + 1);
        Ok(())
    })?;
    sum.failed = failed.into_inner();
    sum.files = jobs.len() - sum.failed;
    Ok(sum)
}

/// Liczba plików do skopiowania (do wskaźnika postępu).
pub fn file_count(series: &[(&Study, &Series)]) -> usize {
    series
        .iter()
        .filter(|(_, se)| !se.may_have_burned_in_text)
        .map(|(_, se)| se.slices.iter().map(|s| &s.path).collect::<HashSet<_>>().len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sztuczny plik z danymi wpisanymi w różne pola, także opisowe, prywatne i w sekwencji.
    fn write_sample(path: &Path, study: &str, date: &str, z: f64, burned: bool) {
        let mut o = InMemDicomObject::new_empty();
        let mut s = |t: Tag, vr: VR, v: &str| {
            o.put_str(t, vr, v);
        };
        s(tags::SOP_CLASS_UID, VR::UI, "1.2.840.10008.5.1.4.1.1.4");
        s(tags::SOP_INSTANCE_UID, VR::UI, &format!("1.2.3.{study}.{}", z as i64));
        s(tags::STUDY_INSTANCE_UID, VR::UI, &format!("1.2.3.{study}"));
        s(tags::SERIES_INSTANCE_UID, VR::UI, &format!("1.2.3.{study}.99"));
        s(tags::FRAME_OF_REFERENCE_UID, VR::UI, "1.2.3.77");
        s(tags::MODALITY, VR::CS, "MR");
        s(tags::STUDY_DATE, VR::DA, date);
        s(tags::PATIENT_NAME, VR::PN, "SEKRETNA^OSOBA");
        s(tags::PATIENT_ID, VR::LO, "SEKRET123");
        s(tags::PATIENT_AGE, VR::AS, "093Y");
        s(tags::PATIENT_BIRTH_DATE, VR::DA, "19330102");
        s(tags::INSTITUTION_NAME, VR::LO, "SEKRETNA KLINIKA");
        s(tags::DEVICE_SERIAL_NUMBER, VR::LO, "SEKRET-SN");
        s(tags::IMAGE_COMMENTS, VR::LT, "SEKRETNY komentarz");
        s(tags::SERIES_DESCRIPTION, VR::LO, "T2 sekretna sag");
        s(tags::BURNED_IN_ANNOTATION, VR::CS, if burned { "YES" } else { "NO" });
        s(tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0");
        s(tags::IMAGE_POSITION_PATIENT, VR::DS, &format!("0\\0\\{z}"));
        s(tags::PIXEL_SPACING, VR::DS, "0.5\\0.5");
        s(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2");
        s(Tag(0x0019, 0x0010), VR::LO, "SEKRETNY PRODUCENT");
        for (t, v) in [
            (tags::ROWS, 2u16),
            (tags::COLUMNS, 2),
            (tags::SAMPLES_PER_PIXEL, 1),
            (tags::BITS_ALLOCATED, 16),
            (tags::BITS_STORED, 16),
            (tags::HIGH_BIT, 15),
            (tags::PIXEL_REPRESENTATION, 0),
        ] {
            o.put(DataElement::new(t, VR::US, dicom_value!(U16, v)));
        }
        let mut item = InMemDicomObject::new_empty();
        item.put_str(tags::PATIENT_ID, VR::LO, "SEKRET123");
        o.put(DataElement::new(tags::REQUEST_ATTRIBUTES_SEQUENCE, VR::SQ, DataSetSequence::from(vec![item.clone()])));
        o.put(DataElement::new(Tag(0x5200, 0x9229), VR::SQ, DataSetSequence::from(vec![item])));
        o.put(DataElement::new(tags::PIXEL_DATA, VR::OW, dicom_value!(U16, [1, 2, 3, 40])));
        let meta = FileMetaTableBuilder::new()
            .transfer_syntax("1.2.840.10008.1.2.1")
            .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.4")
            .media_storage_sop_instance_uid(format!("1.2.3.{study}.{}", z as i64))
            .build()
            .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        o.with_exact_meta(meta).write_to_file(path).unwrap();
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mri-anon-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn export_removes_personal_data_and_keeps_images() {
        let dir = temp("export");
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        for z in 0..3 {
            write_sample(&src.join(format!("a{z}.dcm")), "1", "20250310", z as f64, false);
        }
        write_sample(&src.join("b.dcm"), "2", "20260315", 0.0, false);
        write_sample(&src.join("c.dcm"), "3", "20260315", 0.0, true);
        let lib = library::scan(&src, None);
        let all: Vec<_> = lib.all_series().collect();
        assert_eq!(file_count(&all), 4);
        let sum = export(&src, &all, &dst, false, &|_| {}).unwrap();
        assert_eq!((sum.files, sum.failed, sum.series.len(), sum.skipped_series.len()), (4, 0, 2, 1));

        for e in walkdir::WalkDir::new(&dst).into_iter().flatten().filter(|e| e.file_type().is_file()) {
            let raw = std::fs::read(e.path()).unwrap();
            let txt = String::from_utf8_lossy(&raw).to_lowercase();
            for bad in ["sekret", "osoba", "1933", "1.2.3.", "2025031", "2026031", "093y"] {
                assert!(!txt.contains(bad), "{bad} w {}", e.path().display());
            }
        }
        let out = library::scan(&dst, None);
        assert_eq!(out.studies.len(), 2);
        let day = |s: &str| days_from_civil(s[..4].parse().unwrap(), s[4..6].parse().unwrap(), s[6..].parse().unwrap());
        assert_eq!(day(&out.studies[1].date) - day(&out.studies[0].date), 370); // odstęp jak w oryginale
        let se = &out.studies[0].series[0];
        assert_eq!((se.slices.len(), se.slice_gap(), se.pixel_spacing), (3, Some(1.0), Some((0.5, 0.5))));
        assert_eq!(se.description, "T2 [hidden] sag");
        assert_eq!(se.frame_of_reference, out.studies[1].series[0].frame_of_reference);
        let f = crate::imaging::load_frame(&se.slices[0].path, 0).unwrap();
        assert!(matches!(&f.pixels, crate::imaging::Pixels::Gray(v) if v == &[1.0, 2.0, 3.0, 40.0]));

        // niepusty folder i folder wewnątrz badania są odrzucane
        assert!(export(&src, &all, &dst, false, &|_| {}).is_err());
        assert!(export(&src, &all, &src.join("kopia"), false, &|_| {}).is_err());
        assert!(!src.join("kopia").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates_convert_both_ways() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2024, 12, 31), (1899, 3, 1)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        let k = Key { hash: [RandomState::new(), RandomState::new()], days: 1 };
        assert_eq!(k.date("20240301"), "20240229");
        assert_eq!(k.date("20240101123000.5"), "20231231123000.5");
        assert_eq!(k.date("??"), "");
    }
}
