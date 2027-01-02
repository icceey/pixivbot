use super::legacy_v0::{
    migrate_toml_document, MigrationReport, DIRECT_KEY_MAPPINGS, REMOVED_DOWNLOAD_THRESHOLD_ENV,
};
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

const USAGE: &str =
    "Usage: pixivbot migrate-config <path> [--output <path> | -o <path> | --in-place]";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Stdout,
    InPlace,
    File(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MigrateArgs {
    pub input: PathBuf,
    pub mode: OutputMode,
}

pub(crate) fn parse_args(args: &[OsString]) -> Result<Option<MigrateArgs>> {
    let mut input: Option<PathBuf> = None;
    let mut in_place = false;
    let mut output: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            return Ok(None);
        } else if arg == "--in-place" {
            in_place = true;
        } else if arg == "--output" || arg == "-o" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| anyhow!("Missing path after --output/-o\n{USAGE}"))?;
            if output.replace(PathBuf::from(value)).is_some() {
                bail!("--output/-o specified more than once\n{USAGE}");
            }
        } else if let Some(rest) = arg.to_str().and_then(|s| s.strip_prefix("--output=")) {
            if rest.is_empty() {
                bail!("Missing path after --output=\n{USAGE}");
            }
            if output.replace(PathBuf::from(rest)).is_some() {
                bail!("--output/-o specified more than once\n{USAGE}");
            }
        } else if arg.to_str().is_some_and(|s| s.starts_with('-')) {
            bail!("Unknown option '{}'\n{USAGE}", arg.to_string_lossy());
        } else if input.replace(PathBuf::from(arg)).is_some() {
            bail!(
                "Unexpected extra positional argument '{}'\n{USAGE}",
                arg.to_string_lossy()
            );
        }
        i += 1;
    }

    if in_place && output.is_some() {
        bail!("--in-place and --output/-o cannot be used together\n{USAGE}");
    }

    let input = input.ok_or_else(|| anyhow!("Missing config file path\n{USAGE}"))?;
    let mode = if in_place {
        OutputMode::InPlace
    } else if let Some(path) = output {
        OutputMode::File(path)
    } else {
        OutputMode::Stdout
    };

    Ok(Some(MigrateArgs { input, mode }))
}

pub(crate) fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

pub(crate) fn migrate_file(
    input: &Path,
    mode: &OutputMode,
) -> Result<(MigrationReport, Option<String>)> {
    let original = std::fs::read_to_string(input)
        .with_context(|| format!("Failed to read config file '{}'", input.display()))?;
    let mut doc: DocumentMut = original
        .parse()
        .with_context(|| format!("Failed to parse TOML in '{}'", input.display()))?;
    let report = migrate_toml_document(&mut doc)?;
    let migrated = doc.to_string();

    match mode {
        OutputMode::Stdout => Ok((report, Some(migrated))),
        OutputMode::File(out_path) => {
            if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create output directory '{}'", parent.display())
                })?;
            }
            std::fs::write(out_path, &migrated).with_context(|| {
                format!(
                    "Failed to write migrated config to '{}'",
                    out_path.display()
                )
            })?;
            Ok((report, None))
        }
        OutputMode::InPlace => {
            if report.has_changes() {
                let backup_path = backup_path_for(input);
                std::fs::write(&backup_path, &original).with_context(|| {
                    format!("Failed to create backup file '{}'", backup_path.display())
                })?;
                write_atomically(input, &migrated)?;
            }
            Ok((report, None))
        }
    }
}

fn write_atomically(target: &Path, contents: &str) -> Result<()> {
    let mut tmp_os = target.as_os_str().to_os_string();
    tmp_os.push(".migrate.tmp");
    let tmp_path = PathBuf::from(tmp_os);
    std::fs::write(&tmp_path, contents)
        .with_context(|| format!("Failed to write temporary file '{}'", tmp_path.display()))?;
    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Failed to replace '{}' with migrated config",
                target.display()
            )
        });
    }
    Ok(())
}

pub fn run(args: &[OsString]) -> Result<()> {
    let Some(parsed) = parse_args(args)? else {
        println!("{USAGE}");
        return Ok(());
    };

    let (report, stdout_toml) = migrate_file(&parsed.input, &parsed.mode)?;
    let summary = format_report(&parsed, &report);

    if let Some(toml_text) = stdout_toml {
        print!("{toml_text}");
        eprint!("{summary}");
    } else {
        print!("{summary}");
    }

    Ok(())
}

fn format_report(args: &MigrateArgs, report: &MigrationReport) -> String {
    let mut out = String::new();
    if !report.has_changes() {
        out.push_str(&format!(
            "No legacy v0.x keys found in '{}'; config is already in v1.0 format.\n",
            args.input.display()
        ));
        if let OutputMode::File(path) = &args.mode {
            out.push_str(&format!(
                "Wrote unchanged config to '{}'.\n",
                path.display()
            ));
        }
        return out;
    }

    match &args.mode {
        OutputMode::InPlace => {
            let backup = backup_path_for(&args.input);
            out.push_str(&format!(
                "Migrated '{}' in place (backup saved to '{}').\n",
                args.input.display(),
                backup.display()
            ));
        }
        OutputMode::File(path) => {
            out.push_str(&format!(
                "Migrated '{}' -> '{}'.\n",
                args.input.display(),
                path.display()
            ));
        }
        OutputMode::Stdout => {
            out.push_str(&format!(
                "Migrated '{}' (preview written to stdout).\n",
                args.input.display()
            ));
        }
    }

    if !report.migrated.is_empty() {
        out.push_str("\nMigrated keys:\n");
        for (old_key, new_key) in &report.migrated {
            out.push_str(&format!("  - {old_key} -> {new_key}\n"));
        }
    }

    if !report.removed.is_empty() {
        out.push_str("\nRemoved keys:\n");
        for item in &report.removed {
            out.push_str(&format!("  - {item}\n"));
        }
    }

    if !report.added.is_empty() {
        out.push_str("\nAdded compatibility keys:\n");
        for item in &report.added {
            out.push_str(&format!("  - {item}\n"));
        }
    }

    if !report.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for warning in &report.warnings {
            out.push_str(&format!("  - {warning}\n"));
        }
    }

    out.push_str("\nPIX__* environment variable mapping (v0.x -> v1.0):\n");
    for mapping in DIRECT_KEY_MAPPINGS {
        out.push_str(&format!(
            "  - {} -> {}\n",
            mapping.old_env(),
            mapping.new_env()
        ));
    }
    out.push_str(&format!(
        "  - {} -> (removed; use /download ... out=file|zip)\n",
        REMOVED_DOWNLOAD_THRESHOLD_ENV
    ));
    out.push_str(
        "  - PIX__EHENTAI__SEND_ARCHIVE + PIX__EHENTAI__UPLOAD_TELEGRAPH -> PIX__EHENTAI__DEFAULT_MULTI (and PIX__TELEGRAPH__AUTO_CREATE_ACCOUNT)\n",
    );

    out
}
