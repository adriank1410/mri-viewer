//! Język okien rysowanych przez system (zapis pliku, wybór folderu, pozycje dopisywane do menu).
//!
//! Domyślnie system używa własnego języka. Gdy w ustawieniach programu wybrano inny, trzeba mu o tym powiedzieć
//! przed otwarciem pierwszego okna – później macOS i Windows trzymają już wczytane teksty.
//! Na Linuksie okna wyboru pliku pokazuje osobny proces (portal pulpitu), zawsze w języku sesji.

/// Prosi system o okna w języku `code` (kod z [`crate::i18n::LANGS`]). Nic nie zapisuje w ustawieniach systemu.
/// Zwraca `false`, gdy system tego nie przyjął albo na to nie pozwala.
#[cfg(target_os = "macos")]
pub fn set_language(code: &str) -> bool {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArgumentDomain, NSArray, NSMutableDictionary, NSString, NSUserDefaults};

    let defaults = NSUserDefaults::standardUserDefaults();
    // tak jak argument „-AppleLanguages (pl)” przy uruchomieniu: działa tylko do zamknięcia programu
    // SAFETY: stała z Foundation, dostępna przez cały czas działania programu
    let domain = unsafe { NSArgumentDomain };
    let values: Retained<NSMutableDictionary<NSString, AnyObject>> =
        NSMutableDictionary::dictionaryWithDictionary(&defaults.volatileDomainForName(domain));
    let languages = NSArray::from_retained_slice(&[NSString::from_str(code)]);
    values.insert(&*NSString::from_str("AppleLanguages"), &**languages);
    // SAFETY: słownik zawiera wyłącznie typy dozwolone w ustawieniach (tekst i tablice tekstów)
    unsafe { defaults.setVolatileDomain_forName(&values, domain) };
    true
}

/// Jak wyżej. Windows użyje tego języka, jeśli ma zainstalowany jego pakiet, a w innym razie zostanie przy swoim.
#[cfg(windows)]
pub fn set_language(code: &str) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetProcessPreferredUILanguages(flags: u32, languages: *const u16, count: *mut u32) -> i32;
    }
    const MUI_LANGUAGE_NAME: u32 = 0x8;

    let Some(name) = windows_name(code) else { return false };
    // lista tekstów rozdzielonych zerem i zakończona dodatkowym zerem
    let list: Vec<u16> = name.encode_utf16().chain([0, 0]).collect();
    let mut count = 0;
    // SAFETY: `list` jest poprawnie zakończona i żyje do końca wywołania, `count` to zwykła zmienna lokalna
    let ok = unsafe { SetProcessPreferredUILanguages(MUI_LANGUAGE_NAME, list.as_ptr(), &mut count) };
    ok != 0 && count == 1
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn set_language(_code: &str) -> bool {
    false
}

/// Nazwa języka z regionem, jakiej używają pakiety językowe Windows.
#[cfg(any(windows, test))]
fn windows_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "en" => "en-US",
        "de" => "de-DE",
        "es" => "es-ES",
        "fr" => "fr-FR",
        "it" => "it-IT",
        "pl" => "pl-PL",
        "pt" => "pt-BR",
        "uk" => "uk-UA",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::LANGS;

    #[test]
    fn every_language_has_a_windows_name() {
        for lang in LANGS {
            let name = windows_name(lang.code).unwrap_or_else(|| panic!("brak nazwy dla {}", lang.code));
            assert!(name.starts_with(lang.code));
        }
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn system_accepts_every_language() {
        crate::i18n::system_language(); // zapamiętuje prawdziwy język systemu, zanim go nadpiszemy
        for lang in LANGS {
            assert!(set_language(lang.code), "{}", lang.code);
            #[cfg(target_os = "macos")]
            assert_eq!(sys_locale::get_locale().as_deref(), Some(lang.code));
        }
    }
}
