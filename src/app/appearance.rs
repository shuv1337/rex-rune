//! Local chrome choice and Rune's native appearance signal.
use super::{
    panel::PanelKind,
    platform::appearance::Desktop,
    theme::{Palette, native_scheme, resolved_palette, set_palette},
    workspace::Workspace,
};
use rex_rune::{
    chrome_theme::{ResolvedTheme, ThemeLibrary},
    platform::dirs::themes_dir_for,
    settings::{ChromeTheme, Settings, TerminalThemeChoice},
    terminal_theme::ThemeDirs,
};
use rune::{Tx, WakeKey};
use std::{path::Path, sync::Arc};

/// How often the file of an imported theme in use is read again, in seconds.
const THEME_FILE_POLL: f64 = 1.;

/// The one wake the theme file's next read is armed under.
const THEME_FILE_WAKE: WakeKey = WakeKey::new(0x0074_6865_6d65);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeSlot {
    Manual,
    Light,
    Dark,
}

impl ChromeSlot {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Theme",
            Self::Light => "Light theme",
            Self::Dark => "Dark theme",
        }
    }

    pub fn chosen(self, settings: &Settings) -> &ChromeTheme {
        match self {
            Self::Manual => &settings.chrome_theme,
            Self::Light => &settings.light_chrome_theme,
            Self::Dark => &settings.dark_chrome_theme,
        }
    }
}

pub struct ChromeState {
    pub library: ThemeLibrary,
    pub palette: Arc<Palette>,
    system_dark: Option<bool>,
    /// What the desktop itself said. Where it states no preference Rune still answers dark;
    /// following the system then draws light instead.
    pub desktop: Desktop,
    /// When the theme file in use is read again, on Rune's clock. None while nothing is
    /// followed: a built-in theme, or a window that is not on screen.
    next_read: Option<f64>,
}

impl ChromeState {
    pub fn new(settings: &Settings, path: &Path, dirs: &ThemeDirs) -> Self {
        let library = ThemeLibrary::selected(
            &themes_dir_for(path),
            dirs,
            &[
                &settings.chrome_theme,
                &settings.dark_chrome_theme,
                &settings.light_chrome_theme,
            ],
        );
        let desktop = super::platform::appearance::current();
        let system_dark = (desktop == Desktop::Neither).then_some(false);
        let (id, theme) =
            library.resolve(active_slot(settings, system_dark.unwrap_or(true)).chosen(settings));
        let palette = resolved_palette(id, theme);
        Self {
            library,
            palette,
            system_dark,
            desktop,
            next_read: None,
        }
    }

    /// Whether native popups and menus follow the system: only while following it and the
    /// desktop states a preference. Otherwise they take the drawn palette's.
    pub fn native_follows(&self, settings: &Settings) -> bool {
        settings.match_system_appearance && self.desktop != Desktop::Neither
    }

    pub fn active_theme(&self, settings: &Settings) -> &ResolvedTheme {
        self.library
            .resolve(active_slot(settings, self.system_dark.unwrap_or(true)).chosen(settings))
            .1
    }

    pub fn waiting_for_system(&self, settings: &Settings) -> bool {
        settings.match_system_appearance && self.system_dark.is_none()
    }
}

/// A new install starts in the desktop's own colours, where the desktop keeps a theme file
/// that can be read now. Every slot takes it, so the desktop's theme is followed whether or
/// not the system's light or dark preference is, and its paired terminal theme comes with it
/// as it does with a palette chosen in the picker. Nothing is written here: the first save
/// writes these like any other choice. Settings that already exist are never changed.
pub fn start_with_desktop_theme(settings: &mut Settings, dirs: &ThemeDirs) {
    if !settings.fresh_install {
        return;
    }
    let mut desktops = dirs.desktop.iter().map(|(name, _)| *name);
    if let Some(name) = desktops.find(|name| dirs.load_desktop(name).is_some()) {
        let theme = ChromeTheme::from_id(&format!("desktop:{name}"));
        // A name `from_id` refuses would come back as Midnight: leave the defaults alone.
        if theme.builtin_preset().is_some() {
            return;
        }
        settings.chrome_theme = theme.clone();
        settings.light_chrome_theme = theme.clone();
        settings.dark_chrome_theme = theme;
        settings.terminal_theme = TerminalThemeChoice::FollowChrome;
    }
}

fn active_slot(settings: &Settings, system_dark: bool) -> ChromeSlot {
    if !settings.match_system_appearance {
        ChromeSlot::Manual
    } else if system_dark {
        ChromeSlot::Dark
    } else {
        ChromeSlot::Light
    }
}

impl Workspace {
    pub fn current_chrome_slot(&self) -> ChromeSlot {
        active_slot(&self.settings, self.chrome.system_dark.unwrap_or(true))
    }

    pub fn chrome_choice(&self, slot: ChromeSlot) -> (&ChromeTheme, &ResolvedTheme) {
        self.chrome.library.resolve(slot.chosen(&self.settings))
    }

    /// Called from Rune's existing frame callback. Rune wakes it on a native appearance
    /// change, including Linux portal updates. Rex schedules no wake or platform query.
    /// A desktop that states no preference is drawn light (see `platform::appearance`).
    pub fn system_appearance(&mut self, tx: &mut Tx) -> bool {
        let desktop = super::platform::appearance::current();
        let desktop_changed = desktop != Desktop::Unread && desktop != self.chrome.desktop;
        if desktop_changed {
            self.chrome.desktop = desktop;
        }
        let dark = if self.chrome.desktop == Desktop::Neither {
            Some(false)
        } else {
            tx.system_dark()
        };
        let Some(dark) = dark else {
            return false;
        };
        if self.chrome.system_dark == Some(dark) && !desktop_changed {
            return false;
        }
        self.chrome.system_dark = Some(dark);
        let follow = self.settings.match_system_appearance;
        let changed = follow && self.sync_chrome(tx);
        if desktop_changed && follow {
            self.handle.set_color_scheme(native_scheme(
                self.chrome.native_follows(&self.settings),
                &self.chrome.palette,
            ));
        }
        changed
    }

    /// Follow the file of the imported theme in use, so a desktop's theme change or an edit
    /// shows without a restart: read it again once `clock` (seconds) reaches the next read,
    /// and ask to be woken for the one after. Only the theme being drawn is read, never the
    /// other slots'. A theme with no file here (a built-in one, or a desktop this computer
    /// does not list) reads nothing and asks for no wake, and neither does a window that is
    /// not on screen: Rune wakes this when it shows again, and the file is read then. A file
    /// that is gone, unreadable or holds no colours keeps the colours it had
    /// (`ThemeLibrary::reload`), and a theme that changed reaches the chrome and, under
    /// Follow chrome, every connected host in the same frame.
    pub(super) fn poll_theme_file(&mut self, clock: f64, tx: &mut Tx) -> bool {
        let chosen = self.current_chrome_slot().chosen(&self.settings);
        if !ThemeLibrary::has_file(&self.theme_dirs, chosen) || !tx.window_visible() {
            if self.chrome.next_read.take().is_some() {
                tx.cancel_wake(THEME_FILE_WAKE);
            }
            return false;
        }
        if let Some(next) = self.chrome.next_read.filter(|&next| clock < next) {
            // The same deadline until it is due, so asking on every poll changes nothing.
            tx.wake_at_key(THEME_FILE_WAKE, next);
            return false;
        }
        let next = clock + THEME_FILE_POLL;
        self.chrome.next_read = Some(next);
        tx.wake_at_key(THEME_FILE_WAKE, next);
        self.chrome.library.reload(
            &themes_dir_for(&self.settings_path),
            &self.theme_dirs,
            chosen,
        );
        self.sync_chrome(tx)
    }

    /// Whether the theme file in use is being followed: a read is armed.
    #[cfg(test)]
    pub fn follows_theme_file(&self) -> bool {
        self.chrome.next_read.is_some()
    }

    pub fn toggle_system_appearance(&mut self, tx: &mut Tx) {
        if self.chrome.desktop == Desktop::Neither {
            self.chrome.system_dark = Some(false);
        } else if let Some(dark) = tx.system_dark() {
            self.chrome.system_dark = Some(dark);
        }
        let follow = !self.settings.match_system_appearance;
        if follow && !self.settings.appearance_slots_seeded {
            let manual = self.settings.chrome_theme.clone();
            let dark = self.chrome_choice(ChromeSlot::Manual).1.palette.dark;
            if dark && self.settings.dark_chrome_theme.is_default() {
                self.settings.dark_chrome_theme = manual;
            } else if !dark && self.settings.light_chrome_theme.is_light_default() {
                self.settings.light_chrome_theme = manual;
            }
        }
        self.settings.appearance_slots_seeded = true;
        self.settings.match_system_appearance = follow;
        self.sync_chrome(tx);
        self.handle.set_color_scheme(native_scheme(
            self.chrome.native_follows(&self.settings),
            &self.chrome.palette,
        ));
        self.save();
    }

    /// Update chrome and the terminal declaration together, without recolouring server output.
    pub(super) fn sync_chrome(&mut self, tx: &mut Tx) -> bool {
        let (id, theme) = self.chrome_choice(self.current_chrome_slot());
        let next_palette =
            (**self.chrome.palette != theme.palette).then(|| resolved_palette(id, theme));
        let next_terminal = (self.settings.terminal_theme == TerminalThemeChoice::FollowChrome
            && !self.chrome.waiting_for_system(&self.settings)
            && self.term_theme.as_ref() != Some(&theme.terminal))
        .then(|| theme.terminal.clone());
        let changed = next_palette.is_some() || next_terminal.is_some();
        if changed {
            tx.instant();
        }
        if let Some(palette) = next_palette {
            if !self.chrome.native_follows(&self.settings)
                && self.chrome.palette.dark != palette.dark
            {
                self.handle.set_color_scheme(native_scheme(false, &palette));
            }
            set_palette(palette.clone());
            self.chrome.palette = palette;
        }
        if let Some(terminal) = next_terminal {
            self.term_theme = Some(terminal);
            self.declare_theme();
        }
        changed
    }

    pub fn set_chrome(&mut self, chrome: ChromeTheme, tx: &mut Tx) {
        let slot = match self.panel.as_ref().map(|p| &p.kind) {
            Some(PanelKind::Chromes(slot)) => *slot,
            _ => self.current_chrome_slot(),
        };
        let selected = match slot {
            ChromeSlot::Manual => &mut self.settings.chrome_theme,
            ChromeSlot::Light => &mut self.settings.light_chrome_theme,
            ChromeSlot::Dark => &mut self.settings.dark_chrome_theme,
        };
        if *selected == chrome {
            return;
        }
        *selected = chrome;
        if slot == self.current_chrome_slot()
            && !self.settings.terminal_theme_chosen
            && self.settings.terminal_theme == TerminalThemeChoice::FollowServer
        {
            self.settings.terminal_theme = TerminalThemeChoice::FollowChrome;
        }
        self.sync_chrome(tx);
        self.save();
    }

    pub fn open_chromes(&mut self, slot: ChromeSlot, tx: &mut Tx) {
        self.chrome.library =
            ThemeLibrary::scan(&themes_dir_for(&self.settings_path), &self.theme_dirs);
        self.sync_chrome(tx);
        self.open_panel(
            PanelKind::Chromes(slot),
            slot.label(),
            &[("", "Filter themes…", "")],
        );
        if let Some(current) = self.entries().iter().position(|e| e.current) {
            let panel = self.panel.as_mut().unwrap();
            panel.selected = current;
            panel.reveal = true;
        }
    }
}
