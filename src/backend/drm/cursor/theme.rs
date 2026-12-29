use std::{
    env,
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
};

use resvg::usvg;
use smithay::{
    input::pointer::CursorIcon,
    reexports::rustix::fs::{Mode, OFlags, open},
};

pub(super) struct Source {
    pub tree: usvg::Tree,
    pub nominal: f64,
    pub hotspot: (f64, f64),
}

impl Source {
    pub fn load(theme: Option<&str>) -> Self {
        if let Some(name) = theme {
            if let Some(source) = resolve(name, &roots()) {
                return source;
            }
            eprintln!("nagi: no usable SVG arrow in cursor theme {name:?}; using built-in arrow");
        }
        Self {
            tree: usvg::Tree::from_str(
                include_str!("../../../../resources/cursor/default.svg"),
                &usvg::Options::default(),
            )
            .expect("invalid built-in cursor SVG"),
            nominal: 16.,
            hotspot: (4., 2.),
        }
    }

    fn read(dir: &Path) -> Option<Self> {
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
        let svg = read_text(&dir.join(file), 1024 * 1024)?;
        let options = usvg::Options {
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: Box::new(|_, _, _| None),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(&svg, &options).ok()?;
        let size = tree.size();
        if tree.root().children().is_empty()
            || [
                size.width() as f64,
                size.height() as f64,
                hotspot.0.abs(),
                hotspot.1.abs(),
            ]
            .into_iter()
            .any(|v| v / nominal > 16.)
        {
            return None;
        }
        Some(Self {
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

const MAX_THEMES: usize = 32;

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

fn lookup(dir: &Path, themes: &mut Vec<PathBuf>) -> Option<Source> {
    let icon = CursorIcon::Default;
    let scalable = dir.join("cursors_scalable");
    for alias in std::iter::once(icon.name()).chain(icon.alt_names().iter().copied()) {
        if let Some(source) = Source::read(&scalable.join(alias)) {
            return Some(source);
        }
    }
    if themes.len() < MAX_THEMES {
        inherit(dir, themes);
    }
    None
}

fn resolve(name: &str, roots: &[PathBuf]) -> Option<Source> {
    // Breadth first: exhaust the selected theme before following inheritance.
    let mut themes = vec![PathBuf::from(name)];
    let mut i = 0;
    while let Some(name) = themes.get(i).cloned() {
        i += 1;
        let source = if name.is_absolute() {
            lookup(&name, &mut themes)
        } else {
            roots
                .iter()
                .find_map(|root| lookup(&root.join(&name), &mut themes))
        };
        if source.is_some() {
            return source;
        }
    }
    None
}
