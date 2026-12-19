use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context};
use md5::{Digest, Md5};

use anime_launcher_sdk::anime_game_core::reqwest::blocking::Client;
use anime_launcher_sdk::config::ConfigExt;
use anime_launcher_sdk::genshin::config::{Config, Schema};
use anime_launcher_sdk::genshin::consts::launcher_dir;

/// Version of the FPS unlocker that supports Genshin Impact 7.3
///
/// AAGL 3.19.x depends on anime-launcher-sdk 1.36.11, which still downloads
/// FPS unlocker 1.2.1 and enforces its MD5 hash. See
/// https://github.com/an-anime-team/an-anime-game-launcher/issues/713
const FPS_UNLOCKER_VERSION: &str = "1.2.4";
const FPS_UNLOCKER_MD5: &str = "c3d51167c95a06f4766da71e1fafdf48";
const FPS_UNLOCKER_URL: &str =
    "https://codeberg.org/mkrsym1/fpsunlock/releases/download/v1.2.4/fpsunlock.exe";

/// Path where the unlocker is exposed inside the bubblewrap sandbox
const SANDBOX_UNLOCKER_DIR: &str = "/tmp/sandbox/anime-game-launcher-fps-unlocker";

struct Folders {
    wine: PathBuf,
    prefix: PathBuf,
    game: PathBuf,
    temp: PathBuf
}

#[derive(Default, Clone)]
struct ConfigRestore {
    restore_enabled: Option<bool>,
    restore_command: Option<(String, Option<String>)>,
    sandbox_bind: Option<(String, Option<String>)>
}

static ACTIVE_RESTORE: Mutex<Option<ConfigRestore>> = Mutex::new(None);

impl ConfigRestore {
    fn revert(&self, config: &mut Schema) {
        if let Some(enabled) = self.restore_enabled {
            if !config.game.enhancements.fps_unlocker.enabled {
                config.game.enhancements.fps_unlocker.enabled = enabled;
            }
        }

        if let Some((injected, original)) = &self.restore_command {
            if config.game.command.as_deref() == Some(injected.as_str()) {
                config.game.command = original.clone();
            }
        }

        if let Some((source, previous)) = &self.sandbox_bind {
            if config.sandbox.mounts.bind.get(source).map(String::as_str)
                == Some(SANDBOX_UNLOCKER_DIR)
            {
                if let Some(previous) = previous {
                    config
                        .sandbox
                        .mounts
                        .bind
                        .insert(source.clone(), previous.clone());
                }
                else {
                    config.sandbox.mounts.bind.remove(source);
                }
            }
        }
    }

    fn restore(&self) {
        let Ok(mut config) = Config::get()
        else {
            return;
        };

        self.revert(&mut config);

        Config::update(config);
    }
}

struct LaunchConfigGuard {
    restore: ConfigRestore
}

impl Drop for LaunchConfigGuard {
    fn drop(&mut self) {
        self.restore.restore();

        *ACTIVE_RESTORE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// Run the game using the FPS unlocker version required by the current game
///
/// The unlocker is prepared and added to the launch command in memory only, so
/// the user's config file is not modified.
pub fn run() -> anyhow::Result<bool> {
    let original = Config::get()?;
    let (prepared, restore) = prepare_config(original)?;

    *ACTIVE_RESTORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(restore.clone());

    let _guard = LaunchConfigGuard {
        restore
    };

    Config::update(prepared);

    anime_launcher_sdk::genshin::game::run()
}

/// Flush the launcher config to disk
///
/// While the game is being launched, the in-memory config contains temporary
/// FPS unlocker adjustments. Revert those adjustments before writing the file
/// so the temporary launch command is never persisted, while keeping any
/// other changes made by the user.
pub fn flush_config() -> anyhow::Result<()> {
    let restore = ACTIVE_RESTORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    if let Some(restore) = restore {
        let mut config = Config::get()?;

        restore.revert(&mut config);

        let path = Config::config_file();
        let content = Config::serialize_schema(config)?;

        std::fs::write(&path, content)
            .with_context(|| format!("Failed to write {}", path.display()))?;

        Ok(())
    }
    else {
        Config::flush()
    }
}

fn prepare_config(mut config: Schema) -> anyhow::Result<(Schema, ConfigRestore)> {
    let mut restore = ConfigRestore::default();

    if !config.game.enhancements.fps_unlocker.enabled {
        return Ok((config, restore));
    }

    restore.restore_enabled = Some(config.game.enhancements.fps_unlocker.enabled);

    tracing::info!("Preparing FPS unlocker v{FPS_UNLOCKER_VERSION}");

    let unlocker_dir = config.game.enhancements.fps_unlocker.path.clone();
    let unlocker = ensure_unlocker(&unlocker_dir).with_context(|| {
        format!(
            "Failed to prepare FPS unlocker in {}",
            unlocker_dir.display()
        )
    })?;

    let unlocker_for_command = if config.sandbox.enabled {
        let unlocker_dir = unlocker
            .parent()
            .context("FPS unlocker binary has no parent directory")?
            .canonicalize()
            .context("Failed to resolve FPS unlocker directory")?;

        let source = unlocker_dir.to_string_lossy().into_owned();
        let previous = config
            .sandbox
            .mounts
            .bind
            .insert(source.clone(), SANDBOX_UNLOCKER_DIR.to_owned());

        restore.sandbox_bind = Some((source, previous));

        PathBuf::from(SANDBOX_UNLOCKER_DIR).join("fpsunlock.exe")
    }
    else {
        unlocker
    };

    let unlocker_command = build_unlocker_command(&config, &unlocker_for_command)?;

    tracing::debug!("FPS unlocker command: {unlocker_command}");

    let game_command = config
        .game
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("%command%");

    let injected_command = format!("{unlocker_command} & {game_command}");

    restore.restore_command = Some((injected_command.clone(), config.game.command.clone()));

    config.game.command = Some(injected_command);

    // Prevent the SDK from replacing the new unlocker with its hardcoded
    // v1.2.1 binary during the launch preparation
    config.game.enhancements.fps_unlocker.enabled = false;

    Ok((config, restore))
}

fn ensure_unlocker(dir: &Path) -> anyhow::Result<PathBuf> {
    let binary = dir.join("fpsunlock.exe");

    if has_expected_md5(&binary)? {
        tracing::debug!(
            "Using FPS unlocker v{FPS_UNLOCKER_VERSION} at {}",
            binary.display()
        );

        return binary
            .canonicalize()
            .context("Failed to resolve FPS unlocker path");
    }

    tracing::info!(
        "Downloading FPS unlocker v{FPS_UNLOCKER_VERSION} to {}",
        dir.display()
    );

    std::fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;

    // Download into a separate file and replace the old binary only after the
    // new one has passed the checksum verification
    let part = dir.join("fpsunlock.exe.part");

    let _ = std::fs::remove_file(&part);

    let client = Client::builder()
        .user_agent("Mozilla/5.0")
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("Failed to create HTTP client")?;

    let mut response = client
        .get(FPS_UNLOCKER_URL)
        .send()
        .context("Failed to download FPS unlocker")?
        .error_for_status()
        .context("Failed to download FPS unlocker")?;

    let mut file = std::fs::File::create(&part)
        .with_context(|| format!("Failed to create {}", part.display()))?;

    std::io::copy(&mut response, &mut file)
        .with_context(|| format!("Failed to write {}", part.display()))?;

    drop(file);

    if !has_expected_md5(&part)? {
        let _ = std::fs::remove_file(&part);

        bail!("Downloaded FPS unlocker has an invalid MD5 checksum");
    }

    std::fs::rename(&part, &binary).with_context(|| {
        format!("Failed to install FPS unlocker to {}", binary.display())
    })?;

    binary
        .canonicalize()
        .context("Failed to resolve FPS unlocker path")
}

fn has_expected_md5(path: &Path) -> anyhow::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }

    let bytes = std::fs::read(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let hash = format!("{:x}", Md5::digest(bytes));

    Ok(hash == FPS_UNLOCKER_MD5)
}

fn build_unlocker_command(config: &Schema, unlocker: &Path) -> anyhow::Result<String> {
    let Some(wine) = config.get_selected_wine()?
    else {
        bail!("Couldn't find wine executable");
    };

    let features = wine
        .features(&config.components.path)?
        .unwrap_or_default();

    let folders = Folders {
        wine: config.game.wine.builds.join(&wine.name),
        prefix: config.game.wine.prefix.clone(),
        game: config
            .game
            .path
            .for_edition(config.launcher.edition)
            .to_path_buf(),
        temp: config
            .launcher
            .temp
            .clone()
            .unwrap_or_else(std::env::temp_dir)
    };

    let run_command = features
        .command
        .filter(|command| !command.trim().is_empty())
        .map(|command| replace_keywords(command, &folders))
        .unwrap_or_else(|| {
            shell_quote(&folders.wine.join(
                wine.files.wine64.unwrap_or(wine.files.wine)
            ))
        });

    let unlocker_config = &config.game.enhancements.fps_unlocker.config;

    Ok(format!(
        "{run_command} {} {} {}",
        shell_quote(unlocker),
        unlocker_config.fps,
        unlocker_config.interval
    ))
}

fn replace_keywords(command: impl ToString, folders: &Folders) -> String {
    let launcher = launcher_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();

    command
        .to_string()
        .replace("%build%", &folders.wine.to_string_lossy())
        .replace("%prefix%", &folders.prefix.to_string_lossy())
        .replace("%game%", &folders.game.to_string_lossy())
        .replace("%launcher%", &launcher)
        .replace("%temp%", &folders.temp.to_string_lossy())
}

fn shell_quote(path: &Path) -> String {
    format!(
        "'{}'",
        path.to_string_lossy().replace('\'', "'\\''")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(
            shell_quote(Path::new("/tmp/a'b")),
            "'/tmp/a'\\''b'"
        );
    }

    #[test]
    fn restore_reverts_temporary_launch_fields() {
        let mut config = Schema::default();

        let injected = "'wine' 'fpsunlock.exe' 120 5000 & %command%";

        config.game.enhancements.fps_unlocker.enabled = false;
        config.game.command = Some(injected.to_owned());
        config.sandbox.mounts.bind.insert(
            "/tmp/unlocker".to_owned(),
            SANDBOX_UNLOCKER_DIR.to_owned()
        );

        let restore = ConfigRestore {
            restore_enabled: Some(true),
            restore_command: Some((injected.to_owned(), None)),
            sandbox_bind: Some(("/tmp/unlocker".to_owned(), None))
        };

        restore.revert(&mut config);

        assert!(config.game.enhancements.fps_unlocker.enabled);
        assert_eq!(config.game.command, None);
        assert!(!config.sandbox.mounts.bind.contains_key("/tmp/unlocker"));
    }
}
