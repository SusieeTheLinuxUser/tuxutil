//! Command line entry point. Port of `tuxutil/cli.py`: same flags, same
//! `--dry-run` semantics, same error mapping (one line, exit code preserved).

use clap::{CommandFactory, Parser, Subcommand};

use crate::runner::{RealRunner, Runner};
use crate::selfupdate;
use crate::system::{self, RunError};

#[derive(Parser)]
#[command(
    name = "tuxutil",
    about = "Winutil for Linux",
    disable_version_flag = true,
    // In every command, a repeated option keeps its last value, as in argparse.
    // List options (--add-pkg, --drivers, ...) still add up.
    args_override_self = true
)]
struct Cli {
    /// print commands instead of running them
    #[arg(long, global = true)]
    dry_run: bool,
    /// print the version (bare, like argparse's action="version")
    #[arg(long)]
    version: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

// The winiso build variant carries every flag. Clap owns that shape.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Commands {
    /// launch the desktop GUI
    Gui,
    /// show distro and missing external tools
    Doctor {
        #[arg(long)]
        json: bool,
        /// install missing tools
        #[arg(long)]
        install: bool,
    },
    /// update the system and flatpaks
    Update,
    /// install and remove catalog apps
    Apps {
        #[command(subcommand)]
        command: AppsCommands,
    },
    /// apply and undo system tweaks
    Tweaks {
        #[command(subcommand)]
        command: TweaksCommands,
    },
    /// build a custom Windows 11 ISO
    Winiso {
        #[command(subcommand)]
        command: Option<WinisoCommands>,
    },
    /// remaster a Linux live ISO
    Linuxiso {
        #[command(subcommand)]
        command: LinuxisoCommands,
    },
    /// write an ISO to a USB stick
    Flash {
        #[command(subcommand)]
        command: FlashCommands,
    },
    /// download supported ISO files
    Iso {
        #[command(subcommand)]
        command: IsoCommands,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum WinisoCommands {
    /// list editions in a Windows ISO
    Info {
        /// path to Windows ISO
        iso: String,
        /// output as JSON
        #[arg(long)]
        json: bool,
    },
    /// describe build options
    Options {
        /// output as JSON
        #[arg(long)]
        json: bool,
    },
    /// build a custom Windows ISO
    Build {
        /// path to source Windows ISO
        iso: String,
        /// output ISO path
        #[arg(short, long)]
        output: String,
        /// edition name or index
        #[arg(long, default_value = "")]
        edition: String,
        /// app name to remove; repeatable
        #[arg(long = "remove-apps", action = clap::ArgAction::Append)]
        remove_apps: Option<Vec<String>>,
        /// app name to keep; repeatable
        #[arg(long = "keep-apps", action = clap::ArgAction::Append)]
        keep_apps: Option<Vec<String>>,
        /// keep OneDrive
        #[arg(long = "no-remove-onedrive")]
        no_remove_onedrive: bool,
        /// remove Microsoft Edge
        #[arg(long = "remove-edge")]
        remove_edge: bool,
        /// skip registry tweaks
        #[arg(long = "no-tweaks")]
        no_tweaks: bool,
        /// don't bypass TPM/Secure Boot/RAM/CPU checks
        #[arg(long = "no-bypass")]
        no_bypass: bool,
        /// local account username
        #[arg(long, default_value = "User")]
        username: String,
        /// local account password. Other processes can read this flag, so prefer the TUXUTIL_PASSWORD environment variable
        #[arg(long, default_value = "")]
        password: String,
        /// system locale (e.g. en-US)
        #[arg(long, default_value = "")]
        locale: String,
        /// keyboard layout
        #[arg(long, default_value = "")]
        keyboard: String,
        /// Windows timezone name
        #[arg(long, default_value = "")]
        timezone: String,
        /// driver directory; repeatable
        #[arg(long = "drivers", action = clap::ArgAction::Append)]
        drivers: Option<Vec<String>>,
        /// keep hibernation enabled
        #[arg(long = "no-disable-hibernation")]
        no_disable_hibernation: bool,
        /// enable OS compaction
        #[arg(long = "compact-os")]
        compact_os: bool,
        /// DANGER: erase disk 0 with no prompt on any PC that boots this media
        #[arg(long = "wipe-disk")]
        wipe_disk: bool,
        /// image compression method
        #[arg(long, default_value = "solid", value_parser = ["solid", "lzx", "none"])]
        compression: String,
        /// working directory for temp files
        #[arg(long = "work-dir")]
        work_dir: Option<String>,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum LinuxisoCommands {
    /// describe a live ISO
    Info {
        iso: String,
        /// output as JSON
        #[arg(long)]
        json: bool,
    },
    /// list build options as JSON for the GUI
    Options {
        /// output as JSON
        #[arg(long)]
        json: bool,
    },
    /// build a customized ISO
    Build {
        iso: String,
        /// output ISO path
        #[arg(short, long)]
        output: String,
        /// package to install; repeatable
        #[arg(long = "add-pkg", action = clap::ArgAction::Append)]
        add_pkg: Vec<String>,
        /// package to remove; repeatable
        #[arg(long = "remove-pkg", action = clap::ArgAction::Append)]
        remove_pkg: Vec<String>,
        /// directory copied onto the live root
        #[arg(long, default_value = "")]
        overlay: String,
        /// script run once on first boot
        #[arg(long = "first-boot", default_value = "")]
        first_boot: String,
        /// hostname written to /etc/hostname
        #[arg(long, default_value = "")]
        hostname: String,
        /// ISO volume label (32 bytes max)
        #[arg(long, default_value = "")]
        label: String,
        /// kernel argument added to every boot entry; repeatable
        #[arg(long = "kernel-arg", action = clap::ArgAction::Append)]
        kernel_arg: Vec<String>,
        /// boot menu timeout in seconds; `-0` parses as zero, like argparse's int
        #[arg(long = "default-timeout", allow_negative_numbers = true)]
        default_timeout: Option<i64>,
        /// compression for the repacked root image. Omitted keeps the source algorithm.
        #[arg(long, value_parser = ["gzip", "xz", "zstd", "lzo"])]
        compression: Option<String>,
    },
}

#[derive(Subcommand)]
enum IsoCommands {
    /// list ISO download sources
    List {
        #[arg(long, required = true)]
        json: bool,
    },
    /// download an ISO by ID or URL
    Download {
        /// catalog ID or http(s) URL; default: $TUXUTIL_DOWNLOAD_URL
        target: Option<String>,
        #[arg(short = 'o', long, conflicts_with = "dir")]
        output: Option<String>,
        #[arg(long)]
        dir: Option<String>,
        #[arg(long)]
        sha256: Option<String>,
    },
}

#[derive(Subcommand)]
enum FlashCommands {
    /// list whole disks and whether they are safe to flash
    List {
        #[arg(long)]
        json: bool,
    },
    /// write an ISO to a whole disk
    Write {
        iso: String,
        device: String,
        /// must exactly equal DEVICE
        #[arg(long)]
        confirm: String,
        /// skip the read-back check
        #[arg(long)]
        no_verify: bool,
        #[arg(long, hide = true)]
        cancel_on_eof: bool,
        /// refuse unless DEVICE is still this disk (the id from `flash list --json`)
        #[arg(long)]
        expect_id: Option<String>,
    },
    #[command(name = "_write", hide = true)]
    WriteRoot {
        iso: String,
        device: String,
        #[arg(long)]
        confirm: String,
        #[arg(long)]
        no_verify: bool,
        #[arg(long)]
        cancel_on_eof: bool,
        #[arg(long)]
        expect_id: Option<String>,
    },
}

fn write_args(
    iso: String,
    device: String,
    confirm: String,
    no_verify: bool,
    cancel_on_eof: bool,
    expect_id: Option<String>,
) -> crate::flash::WriteArgs {
    crate::flash::WriteArgs {
        iso,
        device,
        confirm,
        no_verify,
        cancel_on_eof,
        expect_id,
    }
}

#[derive(Subcommand)]
enum TweaksCommands {
    /// list tweaks
    List {
        #[arg(long)]
        json: bool,
    },
    /// apply tweaks by id
    Apply {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// undo tweaks by id
    Undo {
        #[arg(required = true)]
        ids: Vec<String>,
    },
}

#[derive(Subcommand)]
enum AppsCommands {
    /// list catalog apps
    List {
        #[arg(long)]
        json: bool,
    },
    /// install apps by id
    Install {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// remove apps by id
    Remove {
        #[arg(required = true)]
        ids: Vec<String>,
    },
}

/// A handler error: a plain message (Python's SystemExit, exit 1) or a failed command.
#[derive(Debug)]
pub enum CliErr {
    Msg(String),
    Run(RunError),
}

impl From<RunError> for CliErr {
    fn from(e: RunError) -> Self {
        CliErr::Run(e)
    }
}

/// Map a command failure to the one stderr line and exit code Python prints.
pub fn map_run_error(err: &RunError) -> (i32, String) {
    match err {
        RunError::NotFound(name) => (127, format!("Command not found (exit 127): {name}")),
        RunError::Failed { code, cmd } => {
            let code = if *code > 0 { *code } else { 1 };
            (
                code,
                format!("Command failed (exit {code}): {}", system::shell_join(cmd)),
            )
        }
    }
}

fn cmd_doctor(distro: &system::Distro, json: bool, install: bool) -> Result<i32, CliErr> {
    let missing = system::missing_tools(system::known_tools());
    let tux = selfupdate::status();
    if json {
        let value = serde_json::json!({
            "id": distro.id,
            "name": distro.name,
            "family": distro.family,
            "missing": missing,
            "tuxutil": tux,
        });
        crate::outln!("{}", serde_json::to_string(&value).unwrap());
    } else {
        crate::outln!("Distro: {} (family: {})", distro.name, distro.family);
        crate::outln!(
            "Missing tools: {}",
            if missing.is_empty() {
                "none".into()
            } else {
                missing.join(", ")
            }
        );
        crate::outln!("{}", selfupdate::describe(&tux));
    }
    if install && !missing.is_empty() {
        install_tools(&RealRunner, &distro.family, &missing, json)?;
    }
    Ok(0)
}

/// Install the packages that provide the missing external tools.
fn install_tools(
    runner: &dyn Runner,
    family: &str,
    missing: &[String],
    json: bool,
) -> Result<(), CliErr> {
    let install_cmd = system::install_cmd(family).ok_or_else(|| {
        CliErr::Msg(format!(
            "Don't know how to install packages on family '{family}'."
        ))
    })?;
    let mut pkgs: Vec<String> = missing
        .iter()
        .map(|t| system::tool_package(t, family))
        .collect();
    pkgs.sort();
    pkgs.dedup();
    let mut cmd: Vec<String> = install_cmd.iter().map(|s| s.to_string()).collect();
    cmd.extend(pkgs);
    if json {
        // JSON is already on stdout; the installer must not follow it there.
        return runner.run_as_root_stderr(cmd);
    }
    runner.run_as_root(cmd)
}

fn cmd_update(runner: &dyn Runner, distro: &system::Distro) -> Result<i32, CliErr> {
    match system::update_cmds(&distro.family) {
        Some(cmds) => {
            let cmds: Vec<Vec<String>> = cmds
                .iter()
                .map(|c| c.iter().map(|s| s.to_string()).collect())
                .collect();
            runner.run_as_root(system::sh_all(&cmds))?;
        }
        None => {
            // NixOS is recognized, and an unknown distro too, but neither has an update
            // command. Exit contract (identical to Python's cmd_update): 1 when nothing
            // ran at all (no family command and no flatpak); when flatpak exists it is
            // still updated and the exit stays 0, so a bare 0 never means "system
            // packages updated" on an unsupported family — the stderr line says so.
            eprintln!(
                "Don't know how to update packages on family '{}'.",
                distro.family
            );
            if !runner.has("flatpak") {
                return Ok(1);
            }
        }
    }
    if runner.has("flatpak") {
        runner.run(&[
            "flatpak".to_string(),
            "update".to_string(),
            "-y".to_string(),
        ])?;
    }
    Ok(0)
}

pub fn main() -> i32 {
    // argparse's action="version" fires the moment it sees --version, even when
    // a later subcommand is invalid; clap parses the whole line first and would
    // exit 2. Mirror Python: --version before the subcommand wins.
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--version" => {
                crate::outln!("{}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--dry-run" => {}
            _ => break, // the subcommand: anything after it belongs to its parser
        }
    }
    let cli = Cli::parse();
    system::set_dry_run(cli.dry_run);
    if cli.version {
        crate::outln!("{}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    let command = cli.command.unwrap_or(Commands::Gui);
    // Only the window needs this: its jobs inherit SIGINT, and Cancel sends that.
    // A background CLI job must keep ignoring Ctrl+C, as the shell set it.
    if matches!(command, Commands::Gui) {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
    let result = match command {
        Commands::Gui => {
            #[cfg(feature = "gui")]
            return crate::gui::run(cli.dry_run);
            #[cfg(not(feature = "gui"))]
            {
                eprintln!("this build has no GUI (built without the `gui` feature)");
                return 1;
            }
        }
        Commands::Doctor { json, install } => cmd_doctor(&system::detect(), json, install),
        Commands::Update => cmd_update(&RealRunner, &system::detect()),
        Commands::Apps { command } => {
            let distro = system::detect();
            match command {
                AppsCommands::List { json } => crate::apps::cmd_list(&RealRunner, &distro, json),
                AppsCommands::Install { ids } => {
                    crate::apps::change(&RealRunner, &distro, &ids, "install")
                }
                AppsCommands::Remove { ids } => {
                    crate::apps::change(&RealRunner, &distro, &ids, "remove")
                }
            }
        }
        Commands::Tweaks { command } => {
            let distro = system::detect();
            match command {
                TweaksCommands::List { json } => {
                    crate::tweaks::cmd_list(&RealRunner, &distro, json)
                }
                TweaksCommands::Apply { ids } => {
                    crate::tweaks::run_actions(&RealRunner, &distro, &ids, "apply")
                }
                TweaksCommands::Undo { ids } => {
                    crate::tweaks::run_actions(&RealRunner, &distro, &ids, "undo")
                }
            }
        }
        Commands::Winiso { command } => match command {
            None => {
                let mut cmd = Cli::command();
                if let Some(sub) = cmd.find_subcommand_mut("winiso") {
                    let _ = sub.print_help();
                }
                crate::outln!();
                Ok(1)
            }
            Some(WinisoCommands::Info { iso, json }) => crate::winiso::cmd_info(&iso, json),
            Some(WinisoCommands::Options { json }) => crate::winiso::cmd_options(json),
            Some(WinisoCommands::Build {
                iso,
                output,
                edition,
                remove_apps,
                keep_apps,
                no_remove_onedrive,
                remove_edge,
                no_tweaks,
                no_bypass,
                username,
                password,
                locale,
                keyboard,
                timezone,
                drivers,
                no_disable_hibernation,
                compact_os,
                wipe_disk,
                compression,
                work_dir,
            }) => crate::winiso::cmd_build(&crate::winiso::BuildCli {
                iso,
                output,
                edition,
                remove_apps,
                keep_apps,
                no_remove_onedrive,
                remove_edge,
                no_tweaks,
                no_bypass,
                username,
                password,
                locale,
                keyboard,
                timezone,
                drivers,
                no_disable_hibernation,
                compact_os,
                wipe_disk,
                compression,
                work_dir,
            }),
        },
        Commands::Linuxiso { command } => match command {
            LinuxisoCommands::Info { iso, json } => crate::linuxiso::cmd_info(&iso, json),
            LinuxisoCommands::Options { json } => crate::linuxiso::cmd_options(json),
            LinuxisoCommands::Build {
                iso,
                output,
                add_pkg,
                remove_pkg,
                overlay,
                first_boot,
                hostname,
                label,
                kernel_arg,
                default_timeout,
                compression,
            } => crate::linuxiso::cmd_build(&crate::linuxiso::BuildCli {
                iso,
                output,
                add_pkg,
                remove_pkg,
                overlay,
                first_boot,
                hostname,
                label,
                kernel_arg,
                default_timeout,
                compression: compression.unwrap_or_default(),
            }),
        },
        Commands::Flash { command } => match command {
            FlashCommands::List { json } => crate::flash::cmd_list(json),
            FlashCommands::Write {
                iso,
                device,
                confirm,
                no_verify,
                cancel_on_eof,
                expect_id,
            } => crate::flash::cmd_write(&write_args(
                iso,
                device,
                confirm,
                no_verify,
                cancel_on_eof,
                expect_id,
            )),
            FlashCommands::WriteRoot {
                iso,
                device,
                confirm,
                no_verify,
                cancel_on_eof,
                expect_id,
            } => crate::flash::cmd_write_root(&write_args(
                iso,
                device,
                confirm,
                no_verify,
                cancel_on_eof,
                expect_id,
            )),
        },
        Commands::Iso { command } => match command {
            IsoCommands::List { .. } => crate::isodl::cmd_list(),
            IsoCommands::Download {
                target,
                output,
                dir,
                sha256,
            } => crate::isodl::cmd_download(&crate::isodl::DownloadArgs {
                target,
                output,
                dir,
                sha256,
            }),
        },
    };
    match result {
        Ok(code) => code,
        Err(CliErr::Msg(msg)) => {
            eprintln!("{msg}");
            1
        }
        Err(CliErr::Run(ref e)) => {
            let (code, msg) = map_run_error(e);
            eprintln!("{msg}");
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{argv, FakeRunner};

    #[test]
    fn command_failure_is_one_line() {
        let err = RunError::Failed {
            code: 2,
            cmd: vec!["ufw".into(), "allow".into(), "22/tcp".into()],
        };
        let (code, msg) = map_run_error(&err);
        assert_eq!(code, 2);
        assert_eq!(msg, "Command failed (exit 2): ufw allow 22/tcp");
    }

    #[test]
    fn missing_command_is_one_line() {
        let (code, msg) = map_run_error(&RunError::NotFound("ufw".into()));
        assert_eq!(code, 127);
        assert_eq!(msg, "Command not found (exit 127): ufw");
    }

    #[test]
    fn winiso_options_list_every_build_flag() {
        use std::collections::HashSet;
        let mut cmd = Cli::command();
        let build = cmd
            .find_subcommand_mut("winiso")
            .unwrap()
            .find_subcommand_mut("build")
            .unwrap();
        let mut accepted = HashSet::new();
        for arg in build.get_arguments() {
            if arg.is_global_set() {
                continue;
            }
            if let Some(long) = arg.get_long() {
                let flag = format!("--{long}");
                if flag != "--help" && flag != "--output" {
                    accepted.insert(flag);
                }
            }
        }
        let listed: HashSet<String> = crate::winiso::option_table()
            .iter()
            .filter_map(|opt| opt["flag"].as_str().map(str::to_string))
            .collect();
        let missing: Vec<_> = accepted.difference(&listed).cloned().collect();
        assert!(
            missing.is_empty(),
            "build flags missing from options: {missing:?}"
        );
    }

    #[test]
    fn linuxiso_options_list_every_build_flag() {
        use std::collections::HashSet;
        let mut cmd = Cli::command();
        let build = cmd
            .find_subcommand_mut("linuxiso")
            .unwrap()
            .find_subcommand_mut("build")
            .unwrap();
        let mut accepted = HashSet::new();
        for arg in build.get_arguments() {
            if arg.is_global_set() {
                continue;
            }
            if let Some(long) = arg.get_long() {
                let flag = format!("--{long}");
                if flag != "--help" && flag != "--output" {
                    accepted.insert(flag);
                }
            }
        }
        let listed: HashSet<String> = crate::linuxiso::option_table()
            .iter()
            .filter_map(|opt| opt["flag"].as_str().map(str::to_string))
            .collect();
        let missing: Vec<_> = accepted.difference(&listed).cloned().collect();
        assert!(
            missing.is_empty(),
            "build flags missing from options: {missing:?}"
        );
        let extra: Vec<_> = listed.difference(&accepted).cloned().collect();
        assert!(extra.is_empty(), "options not accepted by build: {extra:?}");
    }

    #[test]
    fn linuxiso_dash_values_round_trip() {
        let args = crate::linuxiso::BuildCli {
            iso: "-in.iso".into(),
            output: "-out.iso".into(),
            add_pkg: vec!["-p".into()],
            remove_pkg: vec![],
            overlay: "-ov".into(),
            first_boot: String::new(),
            hostname: String::new(),
            label: "-L".into(),
            kernel_arg: vec!["-quiet".into()],
            default_timeout: Some(5),
            compression: String::new(),
        };
        let mut argv = vec!["tuxutil".to_string()];
        argv.extend(crate::linuxiso::build_inner_argv(&args));
        let cli = Cli::try_parse_from(&argv).expect("inner argv must parse");
        match cli.command {
            Some(Commands::Linuxiso {
                command:
                    LinuxisoCommands::Build {
                        iso,
                        output,
                        add_pkg,
                        overlay,
                        label,
                        kernel_arg,
                        default_timeout,
                        compression,
                        ..
                    },
            }) => {
                assert_eq!(iso, "-in.iso");
                assert_eq!(output, "-out.iso");
                assert_eq!(add_pkg, vec!["-p".to_string()]);
                assert_eq!(overlay, "-ov");
                assert_eq!(label, "-L");
                assert_eq!(kernel_arg, vec!["-quiet".to_string()]);
                assert_eq!(default_timeout, Some(5));
                assert_eq!(compression, None);
            }
            _ => panic!("expected linuxiso build"),
        }
        let bad = Cli::try_parse_from([
            "tuxutil",
            "linuxiso",
            "build",
            "in.iso",
            "-o",
            "out.iso",
            "--compression=bzip2",
        ]);
        assert!(bad.is_err(), "bzip2 is not a linuxiso compression");
        let empty = Cli::try_parse_from([
            "tuxutil",
            "linuxiso",
            "build",
            "in.iso",
            "-o",
            "out.iso",
            "--compression=",
        ]);
        assert!(empty.is_err(), "an explicit empty compression is rejected");
        let repeated = Cli::try_parse_from([
            "tuxutil",
            "linuxiso",
            "build",
            "in.iso",
            "-o",
            "first.iso",
            "-o",
            "out.iso",
            "--compression=gzip",
            "--compression=zstd",
            "--add-pkg=a",
            "--add-pkg=b",
            "--label=ONE",
            "--label=TWO",
        ])
        .expect("the last valid scalar wins");
        match repeated.command {
            Some(Commands::Linuxiso {
                command:
                    LinuxisoCommands::Build {
                        output,
                        compression,
                        add_pkg,
                        label,
                        ..
                    },
            }) => {
                assert_eq!(output, "out.iso");
                assert_eq!(compression.as_deref(), Some("zstd"));
                assert_eq!(add_pkg, vec!["a".to_string(), "b".to_string()]);
                assert_eq!(label, "TWO");
            }
            _ => panic!("expected linuxiso build"),
        }
        let winiso = "tuxutil --dry-run --dry-run winiso build in.iso -o a.iso -o b.iso \
             --locale en-GB --locale pl-PL --compact-os --compact-os \
             --remove-apps A --remove-apps B --drivers x --drivers y";
        match Cli::try_parse_from(winiso.split_whitespace())
            .expect("winiso takes repeated options too")
            .command
        {
            Some(Commands::Winiso {
                command:
                    Some(WinisoCommands::Build {
                        output,
                        locale,
                        remove_apps,
                        drivers,
                        ..
                    }),
            }) => {
                assert_eq!((output.as_str(), locale.as_str()), ("b.iso", "pl-PL"));
                assert_eq!(remove_apps, Some(vec!["A".into(), "B".into()]));
                assert_eq!(drivers, Some(vec!["x".into(), "y".into()]));
            }
            _ => panic!("expected winiso build"),
        }
        let omitted =
            Cli::try_parse_from(["tuxutil", "linuxiso", "build", "in.iso", "-o", "out.iso"]);
        match omitted.expect("omitted compression").command {
            Some(Commands::Linuxiso {
                command: LinuxisoCommands::Build { compression, .. },
            }) => assert_eq!(compression, None),
            _ => panic!("expected linuxiso build"),
        }
        let replaced_invalid = Cli::try_parse_from([
            "tuxutil",
            "linuxiso",
            "build",
            "in.iso",
            "-o",
            "out.iso",
            "--compression=gzip",
            "--compression=bzip2",
        ]);
        assert!(
            replaced_invalid.is_err(),
            "a later invalid compression is still rejected"
        );
    }

    #[test]
    fn winiso_takes_the_values_the_window_sends() {
        // Paths and names may start with a dash or hold spaces and equals signs.
        let sent = [
            "tuxutil",
            "winiso",
            "build",
            "./-a.iso",
            "-o=-out.iso",
            "--work-dir=-weird dir",
            "--username=ad=min",
            "--drivers=-x",
        ];
        match Cli::try_parse_from(sent).unwrap().command {
            Some(Commands::Winiso {
                command:
                    Some(WinisoCommands::Build {
                        iso,
                        output,
                        work_dir,
                        username,
                        drivers,
                        ..
                    }),
            }) => {
                assert_eq!((iso.as_str(), output.as_str()), ("./-a.iso", "-out.iso"));
                assert_eq!(work_dir.as_deref(), Some("-weird dir"));
                assert_eq!(username, "ad=min");
                assert_eq!(drivers, Some(vec!["-x".into()]));
            }
            _ => panic!("expected winiso build"),
        }
    }

    #[test]
    fn the_root_side_of_a_flash_gets_all_the_user_picked() {
        // Above all the id: without it, the root side can't tell that the stick was swapped.
        let parse = |args: &[String]| match Cli::try_parse_from(args).unwrap().command {
            Some(Commands::Flash {
                command:
                    FlashCommands::Write {
                        iso,
                        device,
                        confirm,
                        no_verify,
                        cancel_on_eof,
                        expect_id,
                    }
                    | FlashCommands::WriteRoot {
                        iso,
                        device,
                        confirm,
                        no_verify,
                        cancel_on_eof,
                        expect_id,
                    },
            }) => write_args(iso, device, confirm, no_verify, cancel_on_eof, expect_id),
            _ => panic!("expected flash write"),
        };
        for (flag, no_verify, cancel) in [
            ("--no-verify", true, false),
            ("--cancel-on-eof", false, true),
        ] {
            let args = parse(&argv(&[
                "tuxutil",
                "flash",
                "write",
                "./-x.iso",
                "/dev/sdb",
                "--confirm",
                "/dev/sdb",
                flag,
                "--expect-id",
                "32017047552:My Stick:S2:7",
            ]));
            let sent = crate::flash::root_argv(&args, args.expect_id.clone()).unwrap();
            assert_eq!(sent[1..3], ["flash", "_write"]);
            let got = parse(&sent);
            assert!(got.iso.starts_with('/') && got.iso.ends_with("/-x.iso"));
            assert_eq!(
                (got.device.as_str(), got.confirm.as_str()),
                ("/dev/sdb", "/dev/sdb")
            );
            assert_eq!((got.no_verify, got.cancel_on_eof), (no_verify, cancel));
            assert_eq!(got.expect_id.as_deref(), Some("32017047552:My Stick:S2:7"));
        }
    }

    #[test]
    fn linuxiso_default_timeout_accepts_negative_number_tokens() {
        let parse = |value: &str| {
            let argv = [
                "tuxutil",
                "linuxiso",
                "build",
                "in.iso",
                "-o",
                "out.iso",
                "--default-timeout",
                value,
            ];
            match Cli::try_parse_from(argv).expect("the value parses").command {
                Some(Commands::Linuxiso {
                    command:
                        LinuxisoCommands::Build {
                            default_timeout, ..
                        },
                }) => default_timeout,
                _ => panic!("expected linuxiso build"),
            }
        };
        // argparse's int() accepts "-0" as zero; clap needs the flag for that.
        assert_eq!(parse("-0"), Some(0));
        // -1 parses too; the build guard rejects it below zero.
        assert_eq!(parse("-1"), Some(-1));
        assert_eq!(parse("5"), Some(5));
    }

    #[test]
    fn signal_exit_maps_to_1() {
        let err = RunError::Failed {
            code: -15,
            cmd: vec!["x".into()],
        };
        let (code, _) = map_run_error(&err);
        assert_eq!(code, 1);
    }

    fn distro(family: &str) -> system::Distro {
        system::Distro {
            id: family.into(),
            name: family.into(),
            family: family.into(),
        }
    }

    #[test]
    fn update_runs_the_system_step_as_root_and_flatpak_as_the_user() {
        let runner = FakeRunner::desktop_user();
        assert_eq!(cmd_update(&runner, &distro("debian")).unwrap(), 0);
        assert_eq!(
            runner.executed(),
            [
                argv(&[
                    "pkexec",
                    "sh",
                    "-c",
                    "apt-get update && env DEBIAN_FRONTEND=noninteractive apt-get dist-upgrade -y -o Dpkg::Options::=--force-confdef,confold"
                ]),
                argv(&["flatpak", "update", "-y"]),
            ]
        );
        let mut runner = FakeRunner::desktop_user();
        runner.dry_run = true;
        assert_eq!(cmd_update(&runner, &distro("arch")).unwrap(), 0);
        assert!(runner.executed().is_empty());
    }

    #[test]
    fn apt_never_stops_at_a_config_file_question() {
        let runner = FakeRunner::desktop_user();
        cmd_update(&runner, &distro("debian")).unwrap();
        install_tools(&runner, "debian", &argv(&["7z"]), false).unwrap();
        for cmd in runner.executed() {
            let cmd = cmd.join(" ");
            // dpkg's own question, and the ones packages ask through debconf (GRUB does).
            for want in ["confold", "DEBIAN_FRONTEND=noninteractive"] {
                assert_eq!(cmd.contains("apt-get"), cmd.contains(want), "{cmd}");
            }
        }
    }

    #[test]
    fn packages_can_ask_in_a_terminal() {
        let mut runner = FakeRunner::desktop_user();
        runner.terminal = true;
        cmd_update(&runner, &distro("debian")).unwrap();
        install_tools(&runner, "debian", &argv(&["7z"]), false).unwrap();
        let keep = "-o Dpkg::Options::=--force-confdef,confold";
        assert_eq!(
            runner
                .executed()
                .iter()
                .map(|c| c.join(" "))
                .collect::<Vec<_>>(),
            [
                format!("pkexec sh -c apt-get update && apt-get dist-upgrade -y {keep}"),
                "flatpak update -y".into(),
                format!("pkexec apt-get install -y {keep} p7zip-full"),
            ]
        );
    }

    #[test]
    fn install_tools_maps_tools_to_packages_once_each() {
        let runner = FakeRunner::desktop_user();
        let missing = argv(&["mksquashfs", "unsquashfs", "7z"]);
        install_tools(&runner, "arch", &missing, false).unwrap();
        assert_eq!(
            runner.executed(),
            [argv(&[
                "pkexec",
                "pacman",
                "-S",
                "--needed",
                "--noconfirm",
                "7zip",
                "squashfs-tools"
            ])]
        );
        assert!(install_tools(&runner, "nixos", &missing, false).is_err());
        assert_eq!(runner.executed().len(), 1);
    }

    #[test]
    fn json_install_still_goes_through_the_runner() {
        let runner = FakeRunner::desktop_user();
        install_tools(&runner, "arch", &argv(&["7z"]), true).unwrap();
        assert_eq!(
            runner.executed(),
            [argv(&[
                "pkexec",
                "pacman",
                "-S",
                "--needed",
                "--noconfirm",
                "7zip"
            ])]
        );
    }
}
