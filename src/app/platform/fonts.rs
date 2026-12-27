//! Installed font families: from fontconfig on Linux, and from Rune's list of Core Text's
//! or DirectWrite's elsewhere.

/// The platform's own monospaced families, tried in order before bundled IBM Plex Mono.
#[cfg(target_os = "macos")]
pub const STAND_INS: &[&str] = &["SF Mono", "Menlo"];
#[cfg(windows)]
pub const STAND_INS: &[&str] = &["Cascadia Mono", "Consolas"];
#[cfg(not(any(target_os = "macos", windows)))]
pub const STAND_INS: &[&str] = &[];

pub const NOT_FOUND: &str = "No installed font family has this name";

/// Logical pixels per point of terminal font size: 4/3 at the 96 dpi reference,
/// 1 on macOS, where a point already is a logical pixel.
pub const PT_TO_PX: f32 = if cfg!(target_os = "macos") {
    1.
} else {
    96. / 72.
};

/// Core Text hides SF Mono's system family. Rune exposes it as `ui-monospace`, but
/// an installed family actually called SF Mono still takes precedence.
const SYSTEM_MONO_NAME: Option<&str> = if cfg!(target_os = "macos") {
    Some("SF Mono")
} else {
    None
};

/// fontconfig lists a family only by resolving it and opening its files, so there the app
/// reads families itself: by name for a launch, all of them on the pickers' thread.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod fontconfig;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use fontconfig as families;

/// Core Text and DirectWrite list every family without opening its files: Rune's list of
/// them answers both a name and the pickers.
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
mod families {
    pub fn named(name: &str) -> Option<(&'static str, &'static [u16])> {
        rune::text::installed_families()
            .iter()
            .find(|family| family.name().eq_ignore_ascii_case(name))
            .map(|family| (family.name(), family.weights()))
    }

    pub fn all() -> impl Iterator<Item = (&'static str, bool)> {
        rune::text::installed_families()
            .iter()
            .map(|family| (family.name(), family.monospace()))
    }
}

/// Whether every installed family has been read, for tests of what a launch reads.
#[cfg(all(test, target_os = "linux"))]
pub use fontconfig::listed_yet;

fn system_mono_name() -> Option<&'static str> {
    SYSTEM_MONO_NAME.filter(|name| families::named(name).is_none())
}

pub fn uses_system_mono(name: &str) -> bool {
    SYSTEM_MONO_NAME.is_some_and(|system| system.eq_ignore_ascii_case(name))
        && system_mono_name().is_some()
}

/// The canonical display name and the name Rune should use in the terminal stack.
pub fn resolve(name: &str) -> Option<(&'static str, &'static str)> {
    if let Some((family, _)) = families::named(name) {
        Some((family, family))
    } else if let Some(system) = system_mono_name().filter(|s| s.eq_ignore_ascii_case(name)) {
        Some((system, "ui-monospace"))
    } else {
        ["monospace", "sans-serif", "serif"]
            .into_iter()
            .find(|generic| generic.eq_ignore_ascii_case(name))
            .map(|generic| (generic, generic))
    }
}

/// The weights the installed family `name` has, lightest first: each static face's own,
/// and every hundred within a variable font's range. Empty when the platform does not list
/// the family (a generic one, or the system's hidden monospaced font), so its weights are
/// not known.
pub fn weights(name: &str) -> &'static [u16] {
    families::named(name).map_or(&[], |(_, weights)| weights)
}

/// Every installed family and whether it is monospaced, for the pickers. On Linux the
/// first call reads them all, which takes seconds where thousands are installed (#524):
/// the pickers' thread makes it, and a launch never does.
pub fn installed() -> impl Iterator<Item = (&'static str, bool)> {
    families::all().chain(system_mono_name().map(|name| (name, true)))
}

#[cfg(test)]
pub const USES_FONTCONFIG: bool = cfg!(target_os = "linux");

/// Fresh test processes, started before Rune or fontconfig has read any font: what this
/// process has read stays read, so a test of a first read runs in one of its own.
#[cfg(all(test, target_os = "linux"))]
pub mod fresh {
    use std::ffi::OsStr;

    /// Runs the test `test` again, alone, in a process with `child` set and `env` set or
    /// (None) removed, and returns what it printed once it has passed.
    pub fn rerun(test: &str, child: (&str, &str), env: &[(&str, Option<&OsStr>)]) -> String {
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        again
            .args(["--exact", test, "--include-ignored", "--nocapture"])
            .env(child.0, child.1);
        for (name, value) in env {
            match value {
                Some(value) => again.env(name, value),
                None => again.env_remove(name),
            };
        }
        let output = again.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }

    /// [`rerun`] with a fontconfig that lists only `fonts`, files of this checkout, under
    /// `rules`: the same families on every machine.
    pub fn rerun_with_fonts(test: &str, child: &str, fonts: &[&str], rules: &str) {
        let fixture = crate::app::scratch::Folder::new("fontconfig");
        std::fs::create_dir(fixture.join("fonts")).unwrap();
        let checkout = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for font in fonts {
            let font = checkout.join(font);
            std::fs::copy(&font, fixture.join("fonts").join(font.file_name().unwrap())).unwrap();
        }
        let config = fixture.join("fonts.conf");
        std::fs::write(
            &config,
            format!(
                r#"<fontconfig>
                <dir prefix="relative">fonts</dir>
                <cachedir prefix="xdg">fontconfig</cachedir>
                {rules}
            </fontconfig>"#
            ),
        )
        .unwrap();
        rerun(
            test,
            (child, "1"),
            &[
                ("FONTCONFIG_FILE", Some(config.as_os_str())),
                ("FONTCONFIG_PATH", Some(fixture.path().as_os_str())),
                ("FONTCONFIG_SYSROOT", None),
                ("XDG_CACHE_HOME", Some(fixture.join("cache").as_os_str())),
                ("RUNE_SYSTEM_FONTS", Some(OsStr::new("on"))),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pt_to_px_is_the_96_dpi_reference_except_on_macos() {
        #[cfg(target_os = "macos")]
        assert_eq!(PT_TO_PX, 1.);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(PT_TO_PX, 4. / 3.);
    }

    #[test]
    fn missing_family_is_not_resolved_to_an_unrelated_face() {
        assert_eq!(resolve("No Such Family 7f3a"), None);
    }

    #[test]
    fn resolves_installed_families_case_insensitively() {
        if let Some((name, _)) = installed().next() {
            let upper = name.to_uppercase();
            if name.eq_ignore_ascii_case(&upper) {
                assert_eq!(resolve(&upper).map(|(name, _)| name), Some(name));
            }
        }
    }

    #[test]
    fn generic_families_are_css_keywords() {
        for name in ["monospace", "sans-serif", "serif"] {
            assert_eq!(resolve(name), Some((name, name)));
        }
    }

    #[test]
    fn weights_are_sorted_and_found_whatever_the_case_or_unknown() {
        assert!(weights("No Such Family 7f3a").is_empty());
        assert!(weights("monospace").is_empty());
        for family in rune::text::installed_families() {
            let listed = weights(&family.name().to_ascii_uppercase());
            assert!(
                !listed.is_empty() || family.weights().is_empty(),
                "{} is found whatever its case",
                family.name()
            );
            assert!(
                listed.windows(2).all(|pair| pair[0] < pair[1]),
                "{listed:?}"
            );
            assert!(listed.iter().all(|w| (1..=1000).contains(w)), "{listed:?}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn installed_family_survives_prepend_first() {
        const CHILD: &str = "REX_TEST_FONTCONFIG_PREPEND_FIRST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(installed().any(|entry| entry == ("Inter", false)));
            assert_eq!(
                resolve("ibm plex mono"),
                Some(("IBM Plex Mono", "IBM Plex Mono")),
                "prepend_first must not hide an explicitly requested installed family"
            );
            assert!(installed().any(|entry| entry == ("IBM Plex Mono", true)));
            return;
        }

        // Start a fresh process before Rune can cache the host's font catalog. The first
        // rule supplies the generic alias a system config can add to a named monospace
        // family. The second mirrors Omarchy's preference.
        fresh::rerun_with_fonts(
            "app::platform::fonts::tests::installed_family_survives_prepend_first",
            CHILD,
            &[
                "vendor/rune/crates/rune/assets/IBMPlexMono-Regular.ttf",
                "vendor/rune/crates/rune/assets/Inter-Medium.ttf",
            ],
            r#"<match target="pattern">
                    <test name="family"><string>IBM Plex Mono</string></test>
                    <edit name="family" mode="append"><string>monospace</string></edit>
                </match>
                <match target="pattern">
                    <test name="family" qual="any"><string>monospace</string></test>
                    <edit name="family" mode="prepend_first" binding="strong"><string>Inter</string></edit>
                </match>"#,
        );
    }

    /// The app reads fontconfig's families itself, so the pickers' read never holds the
    /// lock Rune's font lookups take. What it lists has to stay what Rune lists: the names
    /// Settings shows, the families a terminal picker offers, and the weights the grid's
    /// bold is chosen from. Checked on this machine's families.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_families_listed_are_the_ones_rune_lists() {
        let mut listed = fontconfig::list(&mut fontconfig::system());
        listed.sort_by_key(|family| family.name.to_lowercase());
        let runes: Vec<fontconfig::Listed> = rune::text::installed_families()
            .iter()
            .map(|family| fontconfig::Listed {
                name: family.name().to_owned(),
                mono: family.monospace(),
                weights: family.weights().to_vec(),
            })
            .collect();
        assert_eq!(listed, runes);
    }

    /// Until every family has been listed, one is asked of fontconfig by name, and the
    /// answer has to be the list's, whatever the case asked for.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_family_asked_by_name_is_the_one_listed() {
        let listed = fontconfig::list(&mut fontconfig::system());
        // A collection that has resolved nothing, as a launch's.
        let mut system = fontconfig::system();
        for family in &listed {
            for asked in [family.name.clone(), family.name.to_ascii_uppercase()] {
                assert_eq!(
                    fontconfig::ask(&mut system, &asked),
                    Some((family.name.clone(), family.weights.clone())),
                    "{asked}"
                );
            }
        }
        // What is not listed is not found by name either.
        for missing in ["No Such Family 7f3a", "", " ", ".hidden"] {
            assert_eq!(fontconfig::ask(&mut system, missing), None, "{missing:?}");
        }
        assert_eq!(resolve("No Such Family 7f3a"), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn core_text_lists_menlo_helvetica_and_the_system_mono_family() {
        let find = |name| installed().find(|(listed, _)| *listed == name);
        assert_eq!(find("Menlo"), Some(("Menlo", true)));
        assert_eq!(find("Helvetica"), Some(("Helvetica", false)));
        if uses_system_mono("SF Mono") {
            assert_eq!(find("SF Mono"), Some(("SF Mono", true)));
            assert_eq!(resolve("SF Mono"), Some(("SF Mono", "ui-monospace")));
        } else {
            assert_eq!(resolve("SF Mono"), Some(("SF Mono", "SF Mono")));
        }
    }

    #[test]
    #[cfg(windows)]
    fn direct_write_lists_consolas_and_arial() {
        let find = |name| installed().find(|(listed, _)| *listed == name);
        assert_eq!(find("Consolas"), Some(("Consolas", true)));
        assert_eq!(find("Arial"), Some(("Arial", false)));
        assert_eq!(resolve("consolas"), Some(("Consolas", "Consolas")));
    }
}
