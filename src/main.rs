mod boxdraw;
mod config;
mod font;
mod hints;
mod ipc;
mod lua;
mod portal;
mod pty;
mod render;
mod term;
mod wayland;

use std::path::PathBuf;
use std::process::ExitCode;

use crate::config::{LayerAnchor, LayerConfig};
use crate::lua::{CLIENT_LUA_SRC, LuaHost};

struct CliArgs {
    config: Option<PathBuf>,
    no_plugins: bool,
    check_config: bool,
    title: Option<String>,
    app_id: Option<String>,
    working_directory: Option<PathBuf>,
    shader: Option<PathBuf>,
    layer: Option<LayerConfig>,
    command: Vec<String>,
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = CliArgs {
        config: None,
        no_plugins: false,
        check_config: false,
        title: None,
        app_id: None,
        working_directory: None,
        shader: None,
        layer: None,
        command: Vec::new(),
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("forn {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "lua-api" => {
                print!("{CLIENT_LUA_SRC}");
                return Ok(None);
            }
            "-c" | "--config" => {
                let p = args.next().ok_or("--config requires a file path")?;
                parsed.config = Some(PathBuf::from(p));
            }
            "--noplugin" | "--no-plugins" => {
                parsed.no_plugins = true;
            }
            "--check-config" => {
                parsed.check_config = true;
            }
            "-t" | "--title" => {
                parsed.title = Some(args.next().ok_or("--title requires a value")?);
            }
            "--app-id" | "--class" => {
                parsed.app_id = Some(args.next().ok_or("--app-id requires a value")?);
            }
            "-d" | "--working-directory" => {
                let p = args
                    .next()
                    .ok_or("--working-directory requires a directory path")?;
                parsed.working_directory = Some(PathBuf::from(p));
            }
            "--shader" => {
                let p = args.next().ok_or("--shader requires a .wgsl file path")?;
                parsed.shader = Some(PathBuf::from(p));
            }
            "--layer" => {
                parsed.layer = Some(LayerConfig::default());
            }
            s if s.starts_with("--layer=") => {
                let anchor = LayerAnchor::parse(&s["--layer=".len()..])?;
                parsed.layer = Some(LayerConfig {
                    anchor,
                    ..LayerConfig::default()
                });
            }
            "-e" | "--command" | "--" => {
                parsed.command.extend(args);
                break;
            }
            other => {
                return Err(format!("unknown argument '{other}' (try --help)"));
            }
        }
    }

    Ok(Some(parsed))
}

fn print_help() {
    println!(
        "\
forn {} — lightweight GPU-accelerated native Wayland terminal

USAGE:
  forn [OPTIONS] [-- COMMAND [ARGS...]]
  forn lua-api                   Print the plain-Lua cross-process client library

OPTIONS:
  -c, --config <PATH>            Load a specific init.lua instead of ~/.config/forn/init.lua
      --noplugin                 Skip runtimepath plugin discovery
      --check-config             Validate init.lua and plugins, then exit
  -t, --title <TITLE>            Override initial window title
      --app-id <ID>              Override Wayland xdg_toplevel app_id
  -d, --working-directory <DIR>  Start shell in DIR
      --shader <WGSL>            Apply a custom WGSL post-process fragment shader
      --layer[=ANCHOR]           Run as a Wayland layer-shell overlay (top|bottom|left|right|center)
  -e, --command <CMD...>         Run CMD instead of default shell
  -h, --help                     Show this help
  -V, --version                  Show version",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("forn: {e}");
            return ExitCode::from(2);
        }
    };

    let (lua_host, mut config) = match LuaHost::load(cli.config.as_deref(), cli.no_plugins) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("forn: {e}");
            return ExitCode::FAILURE;
        }
    };

    if cli.check_config {
        println!(
            "forn: config OK (font='{}' {}pt, {}x{}, {} keybindings, config_dir='{}')",
            config.font.family,
            config.font.size,
            config.window.cols,
            config.window.rows,
            config.keys.len(),
            lua_host.config_dir().display()
        );
        return ExitCode::SUCCESS;
    }

    if let Some(title) = cli.title {
        config.window.title = title;
    }
    if let Some(app_id) = cli.app_id {
        config.window.app_id = app_id;
    }
    if let Some(wd) = cli.working_directory {
        config.shell.working_directory = Some(wd);
    }
    if let Some(shader) = cli.shader {
        config.window.shader = Some(shader);
    }
    if let Some(layer) = cli.layer {
        config.window.layer = Some(layer);
    }
    if !cli.command.is_empty() {
        config.shell.program = Some(cli.command[0].clone());
        config.shell.args = cli.command[1..].to_vec();
    }

    if let Err(e) = wayland::run(lua_host, config) {
        eprintln!("forn: {e}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
