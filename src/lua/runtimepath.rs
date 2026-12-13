use std::fs;
use std::path::{Path, PathBuf};

/// Ordered list of configuration/plugin roots following the neovim runtimepath model:
///   system -> user config -> pack/*/start/* -> builtin runtime -> .../after
#[derive(Debug, Clone)]
pub struct RuntimePath {
    pub roots: Vec<PathBuf>,
    pub after_roots: Vec<PathBuf>,
}

impl RuntimePath {
    /// Discover the standard runtimepath for `forn`.
    pub fn discover(config_dir: &Path, builtin_runtime: Option<&Path>) -> Self {
        let mut roots = Vec::new();

        // 1. System config root
        let system_root = PathBuf::from("/etc/xdg/forn");
        if system_root.is_dir() {
            roots.push(system_root);
        }

        // 2. User config root
        roots.push(config_dir.to_path_buf());

        // 3. Packages: <config_dir>/pack/<any>/start/<plugin> (sorted alphabetically)
        let pack_dir = config_dir.join("pack");
        if pack_dir.is_dir() {
            for group in sorted_subdirs(&pack_dir) {
                let start_dir = group.join("start");
                if start_dir.is_dir() {
                    for pkg in sorted_subdirs(&start_dir) {
                        roots.push(pkg);
                    }
                }
            }
        }

        // 4. Built-in runtime shipped alongside the binary (if present)
        if let Some(rt) = builtin_runtime
            && rt.is_dir()
        {
            roots.push(rt.to_path_buf());
        }

        // 5. `after/` override seams in path order (always run last)
        let after_roots = roots
            .iter()
            .map(|r| r.join("after"))
            .filter(|r| r.is_dir())
            .collect();

        Self { roots, after_roots }
    }

    /// Build a Lua `package.path` string covering `<root>/lua/?.lua` and `<root>/lua/?/init.lua`
    /// across all roots (including `after/`).
    pub fn lua_package_path(&self) -> String {
        let mut entries = Vec::new();
        for root in self.roots.iter().chain(self.after_roots.iter()) {
            let lua_dir = root.join("lua");
            if let Some(s) = lua_dir.to_str() {
                entries.push(format!("{s}/?.lua"));
                entries.push(format!("{s}/?/init.lua"));
            }
        }
        entries.join(";")
    }

    /// Collect all `plugin/**/*.lua` files in deterministic order:
    /// path order between roots, alphabetical within each directory, `after/` last.
    pub fn plugin_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for root in &self.roots {
            collect_lua_files(&root.join("plugin"), &mut files);
        }
        for after in &self.after_roots {
            collect_lua_files(&after.join("plugin"), &mut files);
        }
        files
    }
}

fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn collect_lua_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            collect_lua_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("lua") {
            out.push(path);
        }
    }
}

/// Resolve the default user config directory (`$XDG_CONFIG_HOME/forn` or `~/.config/forn`).
pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("forn");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config").join("forn");
    }
    PathBuf::from(".config/forn")
}

/// Resolve optional built-in runtime directory (`$FORN_RUNTIME` or `<exe>/../share/forn/runtime`).
pub fn default_builtin_runtime() -> Option<PathBuf> {
    if let Ok(rt) = std::env::var("FORN_RUNTIME")
        && !rt.is_empty()
    {
        let p = PathBuf::from(rt);
        if p.is_dir() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.parent()?.join("share/forn/runtime");
    candidate.is_dir().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_plugins_in_sorted_path_and_after_order() {
        let tmp = std::env::temp_dir().join(format!("forn-rtp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        fs::create_dir_all(tmp.join("plugin/sub")).unwrap();
        fs::create_dir_all(tmp.join("lua")).unwrap();
        fs::create_dir_all(tmp.join("pack/vendor/start/demo/plugin")).unwrap();
        fs::create_dir_all(tmp.join("after/plugin")).unwrap();

        fs::write(tmp.join("plugin/b.lua"), "").unwrap();
        fs::write(tmp.join("plugin/a.lua"), "").unwrap();
        fs::write(tmp.join("plugin/sub/c.lua"), "").unwrap();
        fs::write(tmp.join("lua/helper.lua"), "").unwrap();
        fs::write(tmp.join("pack/vendor/start/demo/plugin/d.lua"), "").unwrap();
        fs::write(tmp.join("after/plugin/z.lua"), "").unwrap();

        let rtp = RuntimePath::discover(&tmp, None);
        let plugins = rtp.plugin_files();
        let names: Vec<String> = plugins
            .iter()
            .map(|p| p.strip_prefix(&tmp).unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            names,
            vec![
                "plugin/a.lua",
                "plugin/b.lua",
                "plugin/sub/c.lua",
                "pack/vendor/start/demo/plugin/d.lua",
                "after/plugin/z.lua",
            ]
        );
        // `lua/` must never be auto-run as a plugin.
        assert!(!names.iter().any(|n| n.contains("helper.lua")));
        assert!(rtp.lua_package_path().contains("lua/?.lua"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
