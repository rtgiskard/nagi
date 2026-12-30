use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use crate::protocol::cursor::ICONS;
use resvg::usvg;
use smithay::{
    input::pointer::CursorIcon,
    reexports::rustix::fs::{Mode, OFlags, open},
};

const MAX_THEMES: usize = 32;
const MAX_SVG_BYTES: u64 = 1024 * 1024;

pub(super) struct Theme {
    // Index by the local enum, not the protocol's wire numbers.
    icons: Vec<Option<Rc<Source>>>,
}

pub(super) struct Source {
    pub tree: usvg::Tree,
    pub nominal: f64,
    pub hotspot: (f64, f64),
}

impl Theme {
    pub fn load(theme: Option<&str>) -> Self {
        let mut loader = Loader::new();
        if let Some(name) = theme {
            loader.resolve_all(name, &roots());
            if loader.icons[CursorIcon::Default as usize].is_none() {
                eprintln!(
                    "nagi: no usable SVG arrow in cursor theme {name:?}; using built-in arrow"
                );
            }
        }
        let mut builtins = HashMap::new();
        for icon in ICONS {
            if loader.icons[icon as usize].is_some() {
                continue;
            }
            let (name, svg, hotspot) = builtin(icon);
            let source = builtins.entry(name).or_insert_with(|| {
                Rc::new(Source {
                    tree: loader.parse(svg).expect("invalid built-in cursor SVG"),
                    nominal: 16.,
                    hotspot,
                })
            });
            loader.icons[icon as usize] = Some(source.clone());
        }
        Self {
            icons: loader.icons,
        }
    }

    pub fn source(&self, icon: CursorIcon) -> &Rc<Source> {
        self.icons[icon as usize]
            .as_ref()
            .expect("loaded cursor shape")
    }
}

fn builtin(icon: CursorIcon) -> (&'static str, &'static str, (f64, f64)) {
    use CursorIcon::*;
    macro_rules! asset {
        ($name:literal, $x:literal, $y:literal) => {
            (
                $name,
                include_str!(concat!("../../../../resources/cursor/", $name, ".svg")),
                ($x, $y),
            )
        };
    }
    match icon {
        Progress => asset!("progress", 4., 2.),
        Alias => asset!("alias", 4., 2.),
        Copy => asset!("copy", 4., 2.),
        Help => asset!("help", 4., 2.),
        Wait => asset!("wait", 8., 8.),
        NoDrop | NotAllowed => asset!("not-allowed", 8., 8.),
        ZoomIn => asset!("zoom", 6., 6.),
        ZoomOut => asset!("zoom-out", 6., 6.),
        Pointer => asset!("hand", 6., 2.),
        Grab => asset!("grab", 8., 8.),
        Grabbing => asset!("grabbing", 8., 8.),
        Text => asset!("text", 8., 8.),
        VerticalText => asset!("text-horizontal", 8., 8.),
        Crosshair | Cell => asset!("crosshair", 8., 8.),
        Move | AllScroll | AllResize => asset!("move", 8., 8.),
        EResize | WResize | EwResize | ColResize => asset!("resize-ew", 8., 8.),
        NResize | SResize | NsResize | RowResize => asset!("resize-ns", 8., 8.),
        NeResize | SwResize | NeswResize => asset!("resize-nesw", 8., 8.),
        NwResize | SeResize | NwseResize => asset!("resize-nwse", 8., 8.),
        _ => asset!("default", 4., 2.),
    }
}

struct Loader {
    icons: Vec<Option<Rc<Source>>>,
    options: usvg::Options,
    resolvers: usvg::Resolvers<'static>,
}

impl Loader {
    fn new() -> Self {
        let last = ICONS.iter().map(|&icon| icon as usize).max().unwrap();
        Self {
            icons: vec![None; last + 1],
            options: usvg::Options::default(),
            // Cursor themes must not load additional files or embedded images.
            resolvers: usvg::Resolvers {
                image_href: usvg::ImageHrefResolver {
                    resolve_data: Box::new(|_, _, _, _| None),
                    resolve_string: Box::new(|_, _, _| None),
                },
            },
        }
    }

    fn parse(&self, svg: &str) -> Result<usvg::Tree, usvg::Error> {
        usvg::Tree::from_str(svg, &self.options, &self.resolvers)
    }

    fn read(&self, dir: &Path) -> Option<Source> {
        let text = read_text(&dir.join("metadata.json"), 64 * 1024)?;
        let metadata: serde_json::Value = serde_json::from_str(&text).ok()?;
        let frame = metadata.as_array()?.first()?;
        let file = Path::new(frame.get("filename")?.as_str()?);
        if !file.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let nominal = frame.get("nominal_size")?.as_f64()?;
        let hotspot = (
            frame.get("hotspot_x")?.as_f64()?,
            frame.get("hotspot_y")?.as_f64()?,
        );
        if nominal <= 0. {
            return None;
        }
        let svg = read_text(&dir.join(file), MAX_SVG_BYTES)?;
        let tree = self.parse(&svg).ok()?;
        let size = tree.size();
        if tree.root().children().is_empty()
            || [
                size.width() as f64,
                size.height() as f64,
                hotspot.0.abs(),
                hotspot.1.abs(),
            ]
            .into_iter()
            .any(|v| !v.is_finite() || v / nominal > 16.)
        {
            return None;
        }
        Some(Source {
            tree,
            nominal,
            hotspot,
        })
    }
}

fn read_text(path: &Path, limit: u64) -> Option<String> {
    // A symlink to a FIFO must not stall startup before the regular-file check.
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    let file = File::from(open(path, flags, Mode::empty()).ok()?);
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > limit {
        return None;
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

fn roots() -> Vec<PathBuf> {
    let home = env::home_dir();
    if let Some(paths) = env::var_os("XCURSOR_PATH").filter(|p| !p.is_empty()) {
        return env::split_paths(&paths)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| match (&home, p.strip_prefix("~")) {
                (Some(home), Ok(rest)) => home.join(rest),
                _ => p,
            })
            .collect();
    }
    let mut roots = Vec::new();
    if let Some(data) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|p| p.join(".local/share")))
    {
        roots.push(data.join("icons"));
    }
    if let Some(home) = home {
        roots.push(home.join(".icons"));
    }
    let dirs = env::var_os("XDG_DATA_DIRS")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    roots.extend(
        env::split_paths(&dirs)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("icons")),
    );
    roots
}

fn inherit(dir: &Path, themes: &mut Vec<PathBuf>) {
    let Some(index) = read_text(&dir.join("index.theme"), 64 * 1024) else {
        return;
    };
    let mut active = false;
    for line in index.lines().map(str::trim) {
        if line.starts_with('[') {
            active = line == "[Icon Theme]";
        }
        let Some((key, parents)) = line.split_once('=') else {
            continue;
        };
        if !active || key.trim() != "Inherits" {
            continue;
        }
        for parent in parents
            .split([',', ';'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            if themes.len() == MAX_THEMES {
                return;
            }
            if !themes.iter().any(|p| p == Path::new(parent)) {
                themes.push(parent.into());
            }
        }
    }
}

impl Loader {
    fn lookup_all(&mut self, dir: &Path, themes: &mut Vec<PathBuf>) {
        let scalable = dir.join("cursors_scalable");
        if scalable.is_dir() {
            for icon in ICONS {
                if self.icons[icon as usize].is_some() {
                    continue;
                }
                for alias in std::iter::once(icon.name()).chain(icon.alt_names().iter().copied()) {
                    if let Some(source) = self.read(&scalable.join(alias)) {
                        self.icons[icon as usize] = Some(Rc::new(source));
                        break;
                    }
                }
            }
        }
        if themes.len() < MAX_THEMES {
            inherit(dir, themes);
        }
    }

    fn resolve_all(&mut self, name: &str, roots: &[PathBuf]) {
        // Exhaust each theme across all roots before following inheritance.
        let mut themes = vec![PathBuf::from(name)];
        let mut seen = HashSet::new();
        let mut i = 0;
        while let Some(name) = themes.get(i).cloned() {
            i += 1;
            if name.is_absolute() {
                if seen.insert(name.clone()) {
                    self.lookup_all(&name, &mut themes);
                }
            } else {
                for root in roots {
                    let path = root.join(&name);
                    if seen.insert(path.clone()) {
                        self.lookup_all(&path, &mut themes);
                    }
                }
            }
            if ICONS
                .iter()
                .all(|&icon| self.icons[icon as usize].is_some())
            {
                break;
            }
        }
    }
}
