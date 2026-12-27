//! The user config: personal settings that apply to every project.
//!
//! It lives at [`user_config_path`] and uses the same keys as a project's `micromux.yaml`, so a
//! setting reads the same in both files.
//! A project's own value takes precedence over the user's.
//! Only `machine` has no counterpart there, because a project is shared between machines.

use std::path::PathBuf;

use codespan_reporting::diagnostic::Diagnostic;
use yaml_spanned::{Spanned, Value};

use super::v1::expect_mapping;
use super::{ConfigError, MouseConfig, parse_optional};

/// Name of the user config file inside micromux's config directory.
pub const USER_CONFIG_FILE_NAME: &str = "config.yaml";

/// Settings from the user config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserConfig {
    /// `machine`: this machine's name on the user's tailnet, a validated hostname label.
    ///
    /// Sessions whose project sets no `session.domain` get hostnames under `<machine>.localhost`.
    pub machine: Option<String>,
    /// `git.metadata`: whether sessions fetch Git context, or `None` for the enabled default.
    pub git_metadata: Option<bool>,
    /// `ui.mouse`: what the TUI may do with the mouse, each part `None` where the file does not
    /// say.
    pub mouse: MouseConfig,
    /// `ui.copy_on_select`: whether finishing a mouse selection copies it, or `None` when the
    /// file does not say.
    pub copy_on_select: Option<bool>,
}

/// Where the user config lives: `micromux/config.yaml` in `$XDG_CONFIG_HOME`, by default
/// `~/.config/micromux/config.yaml`, on macOS as on Linux, and in the roaming application data
/// directory on Windows.
///
/// macOS's `~/Library/Application Support` is passed over because command-line tools keep their
/// settings under `~/.config` there too, where dotfile managers look for them.
///
/// Returns `None` when there is no home directory to put it in.
#[must_use]
pub fn user_config_path() -> Option<PathBuf> {
    if cfg!(windows) {
        crate::project_dir().map(|directories| directories.config_dir().join(USER_CONFIG_FILE_NAME))
    } else {
        xdg_user_config_path(
            std::env::var_os("XDG_CONFIG_HOME"),
            directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()),
        )
    }
}

/// The user config's path under `xdg_config_home`, or under `home`'s `.config` when that is
/// unset, empty or relative, as the XDG base directory specification says.
fn xdg_user_config_path(
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    let config_home = xdg_config_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".config")))?;
    Some(config_home.join("micromux").join(USER_CONFIG_FILE_NAME))
}

/// Parses the text of a user config.
///
/// An empty file is an empty config.
/// Unknown keys are warnings in `diagnostics`, so a file written for a newer micromux still
/// loads.
///
/// # Errors
///
/// Returns an error when the text is not YAML, when its root, `ui`, or `git` is not a mapping,
/// when a known key has a value of the wrong type, or when `machine` is not a hostname label.
pub fn parse_user_config<F: Copy>(
    raw: &str,
    file_id: F,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<UserConfig, ConfigError> {
    let root = yaml_spanned::from_str(raw).map_err(ConfigError::Yaml)?;
    if matches!(root.inner, Value::Null) {
        return Ok(UserConfig::default());
    }
    let (_span, mapping) = expect_mapping(&root, Some("the user config must be a mapping"))?;
    super::v1::warn_unknown_keys(
        mapping,
        &["machine", "ui", "git"],
        "user config",
        file_id,
        false,
        diagnostics,
    );
    let machine = parse_optional::<String>(mapping.get("machine"))?;
    if let Some(machine) = &machine
        && !crate::session::is_hostname_label(machine)
    {
        return Err(ConfigError::InvalidValue {
            message: format!(
                "machine `{}` must be a lowercase hostname label (a-z, 0-9, inner hyphens, at most \
                 63 characters)",
                machine.inner
            ),
            span: machine.span.into(),
        });
    }
    let ui = mapping
        .get("ui")
        .map(|ui| expect_mapping(ui, Some("ui config must be a mapping")))
        .transpose()?
        .map(|(_, ui)| ui);
    if let Some(ui) = ui {
        super::v1::warn_unknown_keys(
            ui,
            &["mouse", "copy_on_select"],
            "ui",
            file_id,
            false,
            diagnostics,
        );
    }
    let mouse = super::v1::parse_mouse_config(
        ui.and_then(|ui| ui.get("mouse")),
        file_id,
        false,
        diagnostics,
    )?;
    let copy_on_select = parse_optional::<bool>(ui.and_then(|ui| ui.get("copy_on_select")))?
        .map(Spanned::into_inner);
    Ok(UserConfig {
        machine: machine.map(Spanned::into_inner),
        git_metadata: super::v1::parse_git_metadata(&root, file_id, false, diagnostics)?,
        mouse,
        copy_on_select,
    })
}

#[cfg(test)]
mod tests {
    use super::{MouseConfig, UserConfig, parse_user_config};
    use color_eyre::eyre;
    use indoc::indoc;
    use similar_asserts::assert_eq;
    use std::path::PathBuf;

    cfg_select! {
        // Windows has no XDG directories; its user config is in the roaming application data.
        windows => {
            #[test]
            fn the_user_config_lives_in_the_roaming_application_data() {
                let Some(path) = super::user_config_path() else {
                    return;
                };
                let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
                assert!(
                    appdata.is_some_and(|appdata| path.starts_with(appdata)),
                    "{}",
                    path.display()
                );
                assert!(path.ends_with("config.yaml"), "{}", path.display());
            }
        }
        _ => {
            #[test]
            fn the_user_config_lives_under_the_xdg_config_home() {
                use super::xdg_user_config_path;

                let home = Some(PathBuf::from("/home/me"));

                // `$XDG_CONFIG_HOME` decides when it is an absolute path.
                assert_eq!(
                    xdg_user_config_path(Some("/xdg".into()), home.clone()),
                    Some(PathBuf::from("/xdg/micromux/config.yaml"))
                );

                // Unset, empty or relative, it falls back to `~/.config`, on macOS as on Linux.
                for xdg in [None, Some("".into()), Some("relative/config".into())] {
                    assert_eq!(
                        xdg_user_config_path(xdg, home.clone()),
                        Some(PathBuf::from("/home/me/.config/micromux/config.yaml"))
                    );
                }

                // Without a home directory there is nowhere to look.
                assert_eq!(xdg_user_config_path(None, None), None);
            }
        }
    }

    #[test]
    fn reads_the_mouse_settings() -> eyre::Result<()> {
        let mut diagnostics = Vec::new();
        let config = parse_user_config(
            indoc::indoc! {r"
                ui:
                  mouse: false
                  copy_on_select: true
            "},
            0usize,
            &mut diagnostics,
        )?;
        assert_eq!(
            config,
            UserConfig {
                machine: None,
                git_metadata: None,
                mouse: MouseConfig::all(false),
                copy_on_select: Some(true),
            }
        );
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    /// A mapping sets only the mouse parts it names, and warns about the ones it does not know.
    #[test]
    fn reads_the_mouse_parts() -> eyre::Result<()> {
        let raw = indoc! {"
            ui:
              mouse:
                select: true
                navigate: false
                hover: true
        "};
        let mut diagnostics = Vec::new();
        let config = parse_user_config(raw, 0usize, &mut diagnostics)?;
        assert_eq!(
            config.mouse,
            MouseConfig {
                select: Some(true),
                navigate: Some(false),
                scroll: None,
            }
        );
        let messages = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(messages, vec!["unknown ui.mouse field `hover`"]);
        Ok(())
    }

    /// The machine name becomes part of hostnames, so only a hostname label is accepted.
    #[test]
    fn reads_the_machine_name() -> eyre::Result<()> {
        let mut diagnostics = Vec::new();
        let config = parse_user_config("machine: desktop\n", 0usize, &mut diagnostics)?;
        assert_eq!(config.machine.as_deref(), Some("desktop"));
        assert_eq!(diagnostics, Vec::new());

        for invalid in ["Desktop", "desktop.example", "-desktop", "''", "[desktop]"] {
            let raw = format!("machine: {invalid}\n");
            assert!(
                parse_user_config(&raw, 0usize, &mut diagnostics).is_err(),
                "{raw:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn empty_files_and_sections_leave_every_setting_unset() -> eyre::Result<()> {
        let mut diagnostics = Vec::new();
        for raw in ["", "# nothing yet\n", "ui: {}\n", "git: {}\n"] {
            assert_eq!(
                parse_user_config(raw, 0usize, &mut diagnostics)?,
                UserConfig::default(),
                "{raw:?}"
            );
        }
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    #[test]
    fn unknown_keys_warn_without_failing() -> eyre::Result<()> {
        let raw = indoc! {"
            theme: dark
            ui:
              mouse: true
              colors: many
        "};
        let mut diagnostics = Vec::new();
        let config = parse_user_config(raw, 0usize, &mut diagnostics)?;

        // The known key still applies, and each unknown one gets a warning of its own.
        assert_eq!(
            config,
            UserConfig {
                machine: None,
                git_metadata: None,
                mouse: MouseConfig::all(true),
                copy_on_select: None,
            }
        );
        let messages = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                "unknown user config field `theme`",
                "unknown ui field `colors`"
            ]
        );
        Ok(())
    }

    #[test]
    fn a_mouse_setting_that_is_not_a_bool_is_an_error() {
        let mut diagnostics = Vec::new();
        assert!(
            parse_user_config(
                indoc::indoc! {r"
                    ui:
                      mouse: sometimes
                "},
                0usize,
                &mut diagnostics
            )
            .is_err()
        );
        assert!(
            parse_user_config(
                indoc::indoc! {r"
                    ui:
                      mouse:
                        scroll: 1
                "},
                0usize,
                &mut diagnostics
            )
            .is_err()
        );
        assert!(parse_user_config("- ui\n", 0usize, &mut diagnostics).is_err());
    }
}
