use librewave_core::{ApplicationId, DefaultInput, InputName};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const MAX_ENTRIES: usize = 2048;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledApplication {
    pub id: String,
    pub name: String,
    pub executable: Option<String>,
    pub icon: Option<PathBuf>,
    pub categories: Vec<String>,
}

impl InstalledApplication {
    #[must_use]
    pub fn stream_identity(&self) -> Option<ApplicationId> {
        self.executable
            .as_deref()
            .and_then(|name| InputName::try_new(name).ok())
            .map(ApplicationId::Executable)
            .or_else(|| InputName::try_new(&self.id).ok().map(ApplicationId::Desktop))
    }

    #[must_use]
    pub fn default_input(&self) -> Option<DefaultInput> {
        let has = |name: &str| self.categories.iter().any(|category| category == name);
        if has("Game") {
            Some(DefaultInput::Game)
        } else if ["InstantMessaging", "Chat", "Telephony", "VideoConference"]
            .iter()
            .any(|name| has(name))
        {
            Some(DefaultInput::VoiceChat)
        } else if has("WebBrowser") {
            Some(DefaultInput::Browser)
        } else if (has("Music") || (has("Audio") && has("Player"))) && !has("Video") {
            Some(DefaultInput::Music)
        } else {
            None
        }
    }
}

#[must_use]
pub fn default_assignments() -> Vec<(ApplicationId, DefaultInput)> {
    installed_applications()
        .iter()
        .filter_map(|app| Some((app.stream_identity()?, app.default_input()?)))
        .collect()
}

#[must_use]
pub fn installed_applications() -> Vec<InstalledApplication> {
    applications_in(&application_directories(), &IconLookup::new())
}

fn applications_in(directories: &[PathBuf], icons: &IconLookup) -> Vec<InstalledApplication> {
    let mut seen = HashSet::new();
    let mut applications = Vec::new();
    'roots: for directory in directories {
        let mut files = Vec::new();
        collect(directory, directory, 0, &mut files);
        files.sort();
        for (id, path) in files {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(entry) = visible_entry(&text) {
                applications.push(InstalledApplication {
                    id,
                    name: entry.name,
                    executable: entry.exec.as_deref().and_then(executable),
                    icon: entry.icon.as_deref().and_then(|icon| icons.find(icon)),
                    categories: entry.categories,
                });
                if applications.len() >= MAX_ENTRIES {
                    break 'roots;
                }
            }
        }
    }
    applications.sort_by(|a, b| {
        a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id))
    });
    applications
}

#[must_use]
pub fn desktop_id(path: &Path) -> Option<String> {
    selected_id(path, &application_directories())
}

fn selected_id(path: &Path, roots: &[PathBuf]) -> Option<String> {
    let relative = roots.iter().find_map(|root| path.strip_prefix(root).ok());
    entry_id(relative.unwrap_or(Path::new(path.file_name()?)))
}

fn entry_id(relative: &Path) -> Option<String> {
    let id = relative.to_str()?.strip_suffix(".desktop")?;
    (!id.is_empty() && !id.ends_with('/')).then(|| id.replace('/', "-"))
}

fn data_directories() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".local/share")));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    let mut directories: Vec<PathBuf> = data_home.into_iter().collect();
    directories.extend(data_dirs.split(':').map(PathBuf::from).filter(|path| path.is_absolute()));
    directories.extend(home.map(|home| home.join(".local/share/flatpak/exports/share")));
    directories.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    let mut unique = HashSet::new();
    directories.retain(|directory| unique.insert(directory.clone()));
    directories
}

fn application_directories() -> Vec<PathBuf> {
    data_directories().into_iter().map(|directory| directory.join("applications")).collect()
}

struct IconLookup {
    roots: Vec<PathBuf>,
    pixmaps: Vec<PathBuf>,
}

impl IconLookup {
    const SIZES: [&str; 8] = ["48", "64", "32", "128", "96", "256", "24", "512"];

    fn new() -> Self {
        let data = data_directories();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut bases: Vec<PathBuf> = home.iter().map(|home| home.join(".icons")).collect();
        bases.extend(data.iter().map(|directory| directory.join("icons")));
        let mut themes = Vec::new();
        if let Some(home) = &home {
            themes.extend(setting(&home.join(".config/kdeglobals"), "Icons", "Theme"));
            themes.extend(setting(
                &home.join(".config/gtk-3.0/settings.ini"),
                "Settings",
                "gtk-icon-theme-name",
            ));
        }
        themes.extend(["breeze", "Adwaita", "hicolor"].map(str::to_owned));
        let mut unique = HashSet::new();
        themes.retain(|theme| unique.insert(theme.clone()));
        let roots = themes
            .iter()
            .flat_map(|theme| bases.iter().map(move |base| base.join(theme)))
            .filter(|root| root.is_dir())
            .collect();
        let pixmaps = data.iter().map(|directory| directory.join("pixmaps")).collect();
        Self { roots, pixmaps }
    }

    fn find(&self, icon: &str) -> Option<PathBuf> {
        let path = Path::new(icon);
        if path.is_absolute() {
            return path.is_file().then(|| path.to_path_buf());
        }
        if icon.contains('/') || icon.is_empty() {
            return None;
        }
        let name = icon.strip_suffix(".png").or_else(|| icon.strip_suffix(".svg")).unwrap_or(icon);
        for root in &self.roots {
            for size in Self::SIZES {
                for directory in [format!("{size}x{size}/apps"), format!("apps/{size}")] {
                    for extension in ["png", "svg"] {
                        let file = root.join(&directory).join(format!("{name}.{extension}"));
                        if file.is_file() {
                            return Some(file);
                        }
                    }
                }
            }
            for directory in ["scalable/apps", "apps/scalable"] {
                let file = root.join(directory).join(format!("{name}.svg"));
                if file.is_file() {
                    return Some(file);
                }
            }
        }
        self.pixmaps
            .iter()
            .flat_map(|directory| {
                ["png", "svg"].map(|extension| directory.join(format!("{name}.{extension}")))
            })
            .find(|file| file.is_file())
    }
}

fn setting(path: &Path, section: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == format!("[{section}]");
        } else if inside
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_owned());
        }
    }
    None
}

fn executable(exec: &str) -> Option<String> {
    let mut words = shlex::Shlex::new(exec);
    let mut env_options = false;
    while let Some(word) = words.next() {
        if env_options && word.starts_with('-') {
            match word.as_str() {
                "-u" | "--unset" | "-C" | "--chdir" => {
                    words.next()?;
                }
                "-" | "--" => env_options = false,
                "-i" | "--ignore-environment" => {}
                _ if word.starts_with("--unset=") || word.starts_with("--chdir=") => {}
                _ => return None,
            }
            continue;
        }
        if word.contains('=') && !word.starts_with('/') {
            env_options = false;
            continue;
        }
        let name = Path::new(&word).file_name()?.to_str()?;
        if name == "env" {
            env_options = true;
            continue;
        }
        return (name != "flatpak" && !name.starts_with('%')).then(|| name.to_owned());
    }
    None
}

fn collect(root: &Path, directory: &Path, depth: usize, files: &mut Vec<(String, PathBuf)>) {
    const MAX_DEPTH: usize = 4;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                collect(root, &path, depth + 1, files);
            }
        } else if let Some(id) = path.strip_prefix(root).ok().and_then(entry_id) {
            files.push((id, path));
        }
    }
}

struct Entry {
    name: String,
    exec: Option<String>,
    icon: Option<String>,
    categories: Vec<String>,
}

fn visible_entry(text: &str) -> Option<Entry> {
    let mut in_entry = false;
    let (mut name, mut application, mut hidden) = (None, false, false);
    let (mut exec, mut icon, mut categories) = (None, None, Vec::new());
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match (key.trim(), value.trim()) {
            ("Name", value) if !value.is_empty() => name = Some(value.to_owned()),
            ("Exec", value) if !value.is_empty() => exec = Some(value.to_owned()),
            ("Icon", value) if !value.is_empty() => icon = Some(value.to_owned()),
            ("Categories", value) => {
                categories =
                    value.split(';').filter(|v| !v.is_empty()).map(str::to_owned).collect();
            }
            ("Type", value) => application = value == "Application",
            ("NoDisplay" | "Hidden", "true") => hidden = true,
            _ => {}
        }
    }
    name.filter(|_| application && !hidden).map(|name| Entry { name, exec, icon, categories })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_visible_application_entries_have_a_name() {
        let entry = "[Desktop Entry]\nType=Application\nName=Spotify\nName[de]=Spotify DE\n\
                     Exec=flatpak run com.spotify.Client\n[Desktop Action New]\nName=New";
        let name = |text| visible_entry(text).map(|entry| entry.name);
        assert_eq!(name(entry).as_deref(), Some("Spotify"));
        assert!(name("[Desktop Entry]\nType=Link\nName=Docs").is_none());
        assert!(name("[Desktop Entry]\nType=Application\nName=X\nNoDisplay=true").is_none());
        assert!(name("[Desktop Entry]\nType=Application\nName=X\nHidden=true").is_none());
        assert!(name("[Other]\nType=Application\nName=X").is_none());
        let fields = visible_entry(entry).expect("entry");
        assert_eq!(fields.icon, None);
        assert_eq!(fields.exec.as_deref(), Some("flatpak run com.spotify.Client"));
    }

    #[test]
    fn categories_choose_a_default_input_and_identity_follows_the_launcher() {
        let app = |categories: &str, executable: Option<&str>| InstalledApplication {
            id: "com.example.App".to_owned(),
            name: "App".to_owned(),
            executable: executable.map(str::to_owned),
            icon: None,
            categories: categories.split(';').map(str::to_owned).collect(),
        };
        let input = |categories| app(categories, None).default_input();
        assert_eq!(input("Audio;Music;Player;AudioVideo"), Some(DefaultInput::Music));
        assert_eq!(input("AudioVideo;Audio;Video;Player;TV"), None);
        assert_eq!(input("AudioVideo;Audio;Mixer"), None);
        assert_eq!(input("Network;InstantMessaging"), Some(DefaultInput::VoiceChat));
        assert_eq!(input("Network;WebBrowser"), Some(DefaultInput::Browser));
        assert_eq!(input("Network;FileTransfer;Game"), Some(DefaultInput::Game));
        assert_eq!(input("Utility"), None);
        let name = |value| InputName::try_new(value).expect("name");
        assert_eq!(
            app("", Some("firefox")).stream_identity(),
            Some(ApplicationId::Executable(name("firefox")))
        );
        assert_eq!(
            app("", None).stream_identity(),
            Some(ApplicationId::Desktop(name("com.example.App")))
        );
        let fields = visible_entry("[Desktop Entry]\nType=Application\nName=X\nCategories=Game;")
            .expect("entry");
        assert_eq!(fields.categories, ["Game"]);
    }

    #[test]
    fn a_long_program_name_still_allows_a_first_run_desktop_assignment() {
        let program = "é".repeat(33);
        let mut app = InstalledApplication {
            id: "org.test.Game".into(),
            name: "Game".into(),
            executable: executable(&format!(r#""/opt/My Games/{program}" %U"#)),
            icon: None,
            categories: vec!["Game".into()],
        };
        assert_eq!(app.executable.as_deref(), Some(program.as_str()));
        assert_eq!(app.default_input(), Some(DefaultInput::Game));
        assert_eq!(
            app.stream_identity(),
            Some(ApplicationId::Desktop(InputName::try_new(&app.id).expect("ID")))
        );
        app.id = program;
        assert_eq!(app.stream_identity(), None);
    }

    #[test]
    fn exec_lines_give_the_program_name_except_for_flatpak_launchers() {
        assert_eq!(executable("/usr/bin/firefox %u").as_deref(), Some("firefox"));
        assert_eq!(executable("env GDK_BACKEND=x11 \"spotify\" %U").as_deref(), Some("spotify"));
        for exec in [
            r#""/opt/My Games/My Game" %U"#,
            r#"/usr/bin/env LANG=en_US "TITLE=New Match" "/opt/My Games/My Game" %u"#,
            r#"env -u DISPLAY -- "/opt/My Games/My Game""#,
            r#"env --unset=DISPLAY --chdir=/opt "/opt/My Games/My Game""#,
        ] {
            assert_eq!(executable(exec).as_deref(), Some("My Game"), "{exec}");
        }
        for exec in ["/opt/-player", "env /opt/-player", "env -- -player", "env MODE=1 -player"] {
            assert_eq!(executable(exec).as_deref(), Some("-player"), "{exec}");
        }
        for exec in ["env -S player other", "/usr/bin/env --split-string=player other"] {
            assert!(executable(exec).is_none(), "{exec}");
        }
        assert!(executable("/usr/bin/flatpak run --branch=stable com.spotify.Client").is_none());
        assert!(executable("/usr/bin/env FOO=1 /usr/bin/flatpak run test.App").is_none());
        assert!(executable(r#""/opt/Incomplete name"#).is_none());
        assert!(executable("").is_none());
    }

    #[test]
    fn icons_resolve_from_themes_absolute_paths_and_pixmaps() {
        let root = std::env::temp_dir().join(format!("librewave-icons-{}", std::process::id()));
        let theme = root.join("hicolor");
        std::fs::create_dir_all(theme.join("48x48/apps")).expect("fixture theme");
        std::fs::create_dir_all(root.join("pixmaps")).expect("fixture pixmaps");
        std::fs::write(theme.join("48x48/apps/org.test.Player.png"), "").expect("theme icon");
        std::fs::write(root.join("pixmaps/legacy.svg"), "").expect("pixmap");
        let lookup = IconLookup { roots: vec![theme.clone()], pixmaps: vec![root.join("pixmaps")] };
        assert_eq!(
            lookup.find("org.test.Player"),
            Some(theme.join("48x48/apps/org.test.Player.png"))
        );
        assert_eq!(lookup.find("org.test.Player.png"), lookup.find("org.test.Player"));
        assert_eq!(lookup.find("legacy"), Some(root.join("pixmaps/legacy.svg")));
        let absolute = root.join("pixmaps/legacy.svg");
        assert_eq!(lookup.find(absolute.to_str().expect("path")), Some(absolute.clone()));
        assert!(lookup.find("missing").is_none());
        assert!(lookup.find("../escape").is_none());
        std::fs::remove_dir_all(&root).expect("fixture cleanup");
    }

    #[test]
    fn desktop_ids_follow_the_specification_and_earlier_directories_win() {
        let root = std::env::temp_dir().join(format!("librewave-entries-{}", std::process::id()));
        let roots = [root.join("user/applications"), root.join("system/applications")];
        let nested = roots[0].join("kde/org.test.Player.desktop");
        std::fs::create_dir_all(nested.parent().expect("parent")).expect("fixture directory");
        std::fs::create_dir_all(&roots[1]).expect("system directory");
        let entry = "[Desktop Entry]\nType=Application\nName=Player\nCategories=Music;\nExec=/usr/bin/env MODE=1 \"/opt/My Player\" %u";
        std::fs::write(&nested, entry).expect("user entry");
        std::fs::write(roots[0].join("readme.txt"), entry).expect("non-entry");
        std::fs::write(
            roots[1].join("kde-org.test.Player.desktop"),
            entry.replace("Player", "System"),
        )
        .expect("system entry");
        let icons = IconLookup { roots: Vec::new(), pixmaps: Vec::new() };
        let applications = applications_in(&roots, &icons);
        assert_eq!(applications.len(), 1);
        let app = &applications[0];
        assert_eq!(app.id, "kde-org.test.Player");
        assert_eq!(app.name, "Player");
        assert_eq!(
            app.stream_identity(),
            Some(ApplicationId::Executable(InputName::try_new("My Player").expect("name")))
        );
        assert_eq!(app.default_input(), Some(DefaultInput::Music));
        assert_eq!(selected_id(&nested, &roots).as_deref(), Some(app.id.as_str()));
        std::fs::remove_dir_all(&root).expect("fixture cleanup");
        assert_eq!(
            desktop_id(Path::new("/x/com.spotify.Client.desktop")).as_deref(),
            Some("com.spotify.Client")
        );
        assert!(desktop_id(Path::new("/usr/bin/spotify")).is_none());
        assert!(desktop_id(Path::new("/x/.desktop")).is_none());
    }

    #[test]
    fn visible_limit_applies_across_roots_before_display_sorting() {
        let root =
            std::env::temp_dir().join(format!("librewave-entry-limit-{}", std::process::id()));
        let roots = [root.join("user"), root.join("system"), root.join("extra")];
        for directory in &roots {
            std::fs::create_dir_all(directory).expect("fixture directory");
        }
        let player = "[Desktop Entry]\nType=Application\nName=Player";
        std::fs::write(roots[0].join("hidden.desktop"), format!("{player}\nHidden=true"))
            .expect("hidden entry");
        for i in 1..MAX_ENTRIES {
            std::fs::write(roots[0].join(format!("{i}.desktop")), player).expect("entry");
        }
        std::fs::write(roots[1].join("audio.desktop"), player.replace("Player", "Audio"))
            .expect("last visible entry");
        std::fs::write(roots[2].join("extra.desktop"), player).expect("extra entry");
        let icons = IconLookup { roots: Vec::new(), pixmaps: Vec::new() };
        let applications = applications_in(&roots, &icons);
        assert_eq!(applications.len(), 2048);
        assert_eq!(applications[0].id, "audio");
        assert!(applications.iter().all(|app| app.id != "extra" && app.id != "hidden"));
        std::fs::remove_dir_all(&root).expect("fixture cleanup");
    }
}
