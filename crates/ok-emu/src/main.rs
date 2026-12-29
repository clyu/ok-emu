//! The ok-emu executable: it chooses the core for a command line and hands it over. What the
//! commands are, take and print is each core's (`ok_api::Core`); the window system is a
//! backend's (`ok_ui::Backend`), chosen here.

mod paths;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;

use clap::{Arg, Command};
use ok_api::{Core, Host};
use ok_ui::Backend;

/// The cores, in the order the help lists them.
static CORES: &[&dyn Core] = &[&okfc::CORE, &oksfc::CORE, &okmd::CORE, &okps::CORE];

/// `--help` of the executable: what it takes itself, and what the cores and the backend add.
fn cli(cores: &[&dyn Core], ui: &dyn Backend) -> Command {
    let mut after = String::from("Cores:\n");
    for core in cores {
        let extensions: Vec<String> = core.extensions().iter().map(|e| format!(".{e}")).collect();
        let _ = writeln!(after, "  {:<8} {} ({})", core.name(), core.system(), extensions.join(", "));
    }
    after.push_str("\nCommands (`ok-emu <COMMAND> --help` tells the arguments of each):\n");
    // A command that several cores have is listed once, as the first of them describes it.
    let mut listed: Vec<String> = Vec::new();
    for core in cores {
        for command in core.cli().get_subcommands() {
            let name = command.get_name();
            if listed.iter().any(|n| n == name) {
                continue;
            }
            listed.push(name.to_owned());
            let has: Vec<&str> =
                cores.iter().filter(|c| c.cli().find_subcommand(name).is_some()).map(|c| c.name()).collect();
            let about = command.get_about().map(ToString::to_string).unwrap_or_default();
            let _ = writeln!(after, "  {name:<8} {about} [{}]", has.join(", "));
        }
    }
    let _ = write!(after, "\n{}", ui.about());
    Command::new("ok-emu")
        .version(env!("CARGO_PKG_VERSION"))
        .about("ok-emu: an emulator of several consoles, each a core of its own")
        .override_usage("ok-emu [--core <NAME>] <COMMAND> [ARGS]...")
        .arg(Arg::new("core").long("core").value_name("NAME").help(
            "The core to use [default: the one that takes the ROM among the arguments, by the extension of its \
             file name; the only one, if there is one core]",
        ))
        .subcommand_required(true)
        .arg_required_else_help(true)
        .allow_external_subcommands(true)
        .after_help(after)
}

/// The core for a command line: the one `named` with `--core`, else the one that claims the
/// extension of the first argument that has one of a core's, else the only core.
fn choose<'a>(cores: &[&'a dyn Core], named: Option<&str>, args: &[OsString]) -> Result<&'a dyn Core, String> {
    let names = || cores.iter().map(|c| c.name()).collect::<Vec<_>>().join(", ");
    if let Some(name) = named {
        let core = cores.iter().find(|c| c.name() == name);
        return core.copied().ok_or_else(|| format!("no core is named '{name}'; the cores are: {}", names()));
    }
    let claimed = args.iter().filter(|arg| !arg.to_string_lossy().starts_with('-')).find_map(|arg| {
        let extension = Path::new(arg).extension()?.to_str()?.to_ascii_lowercase();
        cores.iter().find(|c| c.extensions().contains(&extension.as_str()))
    });
    match (claimed, cores) {
        (Some(core), _) => Ok(*core),
        (None, [only]) => Ok(*only),
        (None, _) => Err(format!(
            "no file among the arguments has an extension that tells which core to use; name the core with --core \
             before the command: {}",
            names()
        )),
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            // Warnings are shown by default: they explain problems the user can fix (e.g. a
            // gamepad without a mapping).
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
                .from_env_lossy(),
        )
        .with_writer(std::io::stderr)
        .init();

    let config_dir = paths::config_dir();
    let ui = ok_ui_sdl::SdlBackend::new(config_dir.clone());
    let matches = cli(CORES, &ui).get_matches();
    let (command, rest) = matches.subcommand().expect("clap requires a command");
    let args: Vec<OsString> = rest.get_many::<OsString>("").map(|args| args.cloned().collect()).unwrap_or_default();
    let core =
        choose(CORES, matches.get_one::<String>("core").map(String::as_str), &args).map_err(anyhow::Error::msg)?;
    let line = [OsString::from("ok-emu"), OsString::from(command)].into_iter().chain(args);
    let core_matches = core.cli().name("ok-emu").bin_name("ok-emu").get_matches_from(line);
    let host = Host { ui: &ui, data_dir: paths::data_dir().join(core.name()), config_dir };
    core.run(&core_matches, &host)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core that takes files of `extensions` and has one command.
    struct Fake(&'static str, &'static [&'static str]);

    impl Core for Fake {
        fn name(&self) -> &'static str {
            self.0
        }

        fn system(&self) -> &'static str {
            "a console"
        }

        fn extensions(&self) -> &'static [&'static str] {
            self.1
        }

        fn cli(&self) -> Command {
            Command::new("ok-emu").subcommand(Command::new("run").about("Run a ROM"))
        }

        fn run(&self, _: &clap::ArgMatches, _: &Host<'_>) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_file_name_chooses_the_core() {
        let (nes, sfc) = (Fake("nes", &["nes"]), Fake("sfc", &["sfc", "smc"]));
        let cores: [&dyn Core; 2] = [&nes, &sfc];
        let chosen = |named, line: &[&str]| choose(&cores, named, &args(line)).map(|c| c.name());
        assert_eq!(chosen(None, &["game.nes", "--headless"]), Ok("nes"));
        assert_eq!(chosen(None, &["--record", "movie.okmv", "roms/Game (J).SMC"]), Ok("sfc"));
        assert_eq!(chosen(Some("nes"), &["game.sfc"]), Ok("nes"), "--core wins");
        assert!(chosen(None, &["--headless", "--mcp", "stdio"]).unwrap_err().contains("--core"));
        assert!(chosen(None, &["--note=a.nes"]).is_err(), "an option is no file");
        assert!(chosen(Some("md"), &["game.nes"]).unwrap_err().contains("nes, sfc"));
        // With one core, no file is needed to tell.
        assert_eq!(choose(&cores[..1], None, &args(&["--help"])).map(|c| c.name()), Ok("nes"));
    }

    #[test]
    fn help_lists_the_cores_and_their_commands() {
        struct NoUi;
        impl Backend for NoUi {
            fn about(&self) -> String {
                "No window.".into()
            }

            fn run(&self, _: &ok_ui::WindowOptions, _: ok_ui::Start<'_>) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let (nes, sfc) = (Fake("nes", &["nes"]), Fake("sfc", &["sfc", "smc"]));
        let help = cli(&[&nes, &sfc], &NoUi).render_help().to_string();
        assert!(help.contains("sfc      a console (.sfc, .smc)"), "{help}");
        assert!(help.contains("run      Run a ROM [nes, sfc]"), "{help}");
        assert!(help.ends_with("No window.\n"), "{help}");
        cli(CORES, &NoUi).debug_assert();
    }
}
