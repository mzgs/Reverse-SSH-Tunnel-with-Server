use crate::{settings::Settings, tunnel::Profile};
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, WindowExt,
        button::{Button, ButtonVariants},
        checkbox::Checkbox,
        dialog::{DialogAction, DialogFooter},
        input::{Input, InputState},
    },
    *,
};
use std::path::{Path, PathBuf};

fn private_key_directory(home: &Path) -> PathBuf {
    let ssh = home.join(".ssh");
    if ssh.is_dir() {
        ssh
    } else {
        home.to_path_buf()
    }
}

const IDS: [&str; 9] = [
    "tunnel-name",
    "ssh-server",
    "ssh-user",
    "ssh-port",
    "identity-file",
    "local-host",
    "local-port",
    "remote-port",
    "local-command",
];

pub(crate) fn open(
    path: PathBuf,
    profile: Option<Profile>,
    on_saved: impl Fn(&Profile, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let editing = profile.is_some();
    let form = cx.new(|cx| ProfileForm::new(path, profile.unwrap_or_default(), window, cx));
    let on_saved = std::rc::Rc::new(on_saved);
    window.open_dialog(cx, move |dialog, _, _| {
        let confirm = form.clone();
        let on_saved = on_saved.clone();
        dialog
            .title(if editing {
                "Edit tunnel"
            } else {
                "New reverse tunnel"
            })
            .width(px(620.))
            .child(form.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-profile")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        DialogAction::new().child(Button::new("save-profile").primary().label(
                            if editing {
                                "Save and reconnect"
                            } else {
                                "Save tunnel"
                            },
                        )),
                    ),
            )
            .on_ok(move |_, _, cx| {
                if let Some(profile) = confirm.update(cx, |form, cx| form.save(cx)) {
                    on_saved(&profile, cx);
                    true
                } else {
                    false
                }
            })
    });
}

pub(crate) fn preferences(path: Option<PathBuf>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let preferences = cx.new(|_| Preferences {
        error: path.is_none().then(|| {
            "Settings couldn’t be loaded. Fix the settings file and reopen SSH Tunnel Plus.".into()
        }),
        path,
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("Settings").child(preferences.clone()).footer(
            DialogFooter::new().child(
                Button::new("close-settings")
                    .label("Done")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
        )
    });
}

struct Preferences {
    path: Option<PathBuf>,
    error: Option<String>,
}

impl Preferences {
    fn set_start_at_login(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let result = (|| -> std::io::Result<()> {
            let path = self
                .path
                .as_ref()
                .ok_or_else(|| std::io::Error::other("Settings are unavailable"))?;
            // Read from disk so invalid settings cannot be overwritten by this dialog.
            let mut settings = Settings::read(path)?;
            settings.start_at_login = enabled;
            settings.save(path)?;
            cx.set_global(settings);
            cx.refresh_windows();
            crate::startup::register(path, enabled).map_err(|error| {
                std::io::Error::other(format!(
                    "Preference saved, but couldn’t update launch at login: {error}. Try again or reopen SSH Tunnel Plus."
                ))
            })
        })();
        self.error = result.err().map(|error| error.to_string());
        cx.notify();
    }

    #[cfg(any(target_os = "macos", windows))]
    fn set_minimize_to_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let result = (|| -> std::io::Result<()> {
            let path = self
                .path
                .as_ref()
                .ok_or_else(|| std::io::Error::other("Settings are unavailable"))?;
            // Read from disk so invalid settings cannot be overwritten by this dialog.
            let mut settings = Settings::read(path)?;
            settings.minimize_to_tray = enabled;
            settings.save(path)?;
            cx.set_global(settings);
            cx.refresh_windows();
            crate::tray::sync(cx).map_err(|error| {
                let location = if cfg!(target_os = "macos") {
                    "menu bar"
                } else {
                    "system tray"
                };
                std::io::Error::other(format!(
                    "Preference saved, but couldn’t update the {location} icon: {error}."
                ))
            })
        })();
        self.error = result.err().map(|error| error.to_string());
        cx.notify();
    }
}

impl Render for Preferences {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                Checkbox::new("start-at-login")
                    .label("Start SSH Tunnel Plus when computer starts")
                    .checked(cx.global::<Settings>().start_at_login)
                    .disabled(self.path.is_none())
                    .on_change(cx.listener(|this, enabled, _, cx| {
                        this.set_start_at_login(*enabled, cx);
                    })),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Opens automatically after you sign in. Changes are saved immediately."),
            );
        #[cfg(any(target_os = "macos", windows))]
        let content = {
            let (label, description) = if cfg!(target_os = "macos") {
                (
                    "Minimize to menu bar",
                    "Starts hidden in the menu bar at login, and closing or minimizing hides the window and Dock icon while tunnels keep running. Use Quit to exit.",
                )
            } else {
                (
                    "Minimize to system tray",
                    "Starts hidden in the taskbar tray at login, and closing or minimizing keeps tunnels running in the tray. Use Quit to exit.",
                )
            };
            content
                .child(
                    div()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .pt_3()
                        .child(
                            Checkbox::new("minimize-to-tray")
                                .label(label)
                                .checked(cx.global::<Settings>().minimize_to_tray)
                                .disabled(self.path.is_none())
                                .on_change(cx.listener(|this, enabled, _, cx| {
                                    this.set_minimize_to_tray(*enabled, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(description),
                )
        };
        content.child(
            div()
                .id("startup-error")
                .test_support()
                .role(Role::Status)
                .aria_label(self.error.clone().unwrap_or_default())
                .text_sm()
                .text_color(cx.theme().danger)
                .children(self.error.clone()),
        )
    }
}

struct ProfileForm {
    path: PathBuf,
    profile: Profile,
    inputs: Vec<Entity<InputState>>,
    error: Option<String>,
}

impl ProfileForm {
    fn new(path: PathBuf, profile: Profile, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let values = [
            profile.name.clone(),
            profile.server.clone(),
            profile.user.clone(),
            profile.ssh_port.to_string(),
            profile.identity.clone(),
            profile.local_host.clone(),
            profile.local_port.to_string(),
            profile.remote_port.to_string(),
            profile.local_command.clone(),
        ];
        let placeholders = [
            "e.g. Development app",
            "e.g. 203.0.113.10",
            "e.g. deploy",
            "22",
            "Default keys / SSH agent",
            "127.0.0.1",
            "3000",
            "8080",
            "e.g. cd ~/my-app && npm start",
        ];
        let inputs = values
            .into_iter()
            .zip(placeholders)
            .map(|(value, placeholder)| {
                cx.new(|cx| {
                    let mut state = InputState::new(window, cx).placeholder(placeholder);
                    state.set_value(value, window, cx);
                    state
                })
            })
            .collect();
        Self {
            path,
            profile,
            inputs,
            error: None,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) -> Option<Profile> {
        let result = (|| -> Result<(Settings, Profile), String> {
            let values: Vec<String> = self
                .inputs
                .iter()
                .map(|input| input.read(cx).value().trim().to_string())
                .collect();
            let port = |i: usize| {
                values[i]
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| "Ports must be whole numbers from 1 to 65535.".to_string())
            };
            let mut profile = Profile {
                id: self.profile.id,
                name: values[0].clone(),
                server: values[1].clone(),
                user: values[2].clone(),
                ssh_port: port(3)?,
                identity: values[4].clone(),
                local_host: values[5].clone(),
                local_port: port(6)?,
                remote_port: port(7)?,
                public: self.profile.public,
                local_command: values[8].clone(),
                local_autostart: self.profile.local_autostart,
                autostart: self.profile.autostart,
            };
            profile.validate()?;
            let mut settings = cx.global::<Settings>().clone();
            if profile.id == 0 {
                profile = settings.add_profile(profile)?;
            } else {
                let saved = settings
                    .profiles
                    .iter_mut()
                    .find(|p| p.id == profile.id)
                    .ok_or("This tunnel no longer exists")?;
                *saved = profile.clone();
            }
            settings.save(&self.path).map_err(|e| {
                format!("Couldn’t save the tunnel: {e}. Your previous profiles are preserved.")
            })?;
            Ok((settings, profile))
        })();
        match result {
            Ok((settings, profile)) => {
                cx.set_global(settings);
                cx.refresh_windows();
                Some(profile)
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                None
            }
        }
    }

    fn field(&self, i: usize, label: &'static str) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .text_sm()
            .child(label)
            .child(Input::new(&self.inputs[i]).id(IDS[i]))
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose SSH private key")
            .set_parent(window);
        if let Some(home) = dirs::home_dir() {
            dialog = dialog.set_directory(private_key_directory(&home));
        }
        let picker = dialog.pick_file();
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(file) = result {
                    this.inputs[4].update(cx, |input, cx| {
                        input.set_value(file.path().to_string_lossy().to_string(), window, cx)
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for ProfileForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().flex_col().gap_3()
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(if self.profile.id == 0 { "Forward a port on your SSH server to a service on this device." } else { "Saving restarts the local service and reconnects SSH." }))
            .child(self.field(0, "Tunnel name"))
            .child(div().flex().gap_3().child(self.field(1, "SSH server")).child(self.field(2, "Username")).child(div().w(px(90.)).child(self.field(3, "SSH port"))))
            .child(div().flex().items_end().gap_2().child(self.field(4, "Private key (optional)")).child(Button::new("browse-key").outline().label("Browse…").on_click(cx.listener(|this, _, window, cx| this.browse(window, cx)))))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Leave blank to use default keys or your SSH agent. Load encrypted keys with ssh-add."))
            .child(div().border_t_1().border_color(cx.theme().border).pt_3().flex().gap_3().child(self.field(5, "Local host")).child(self.field(6, "Local port")).child(self.field(7, "Remote port")))
            .child(self.field(8, "Local service command (optional)"))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Runs before SSH connects or when you start the service, stopping any existing listener on the local port first. Use a foreground command; include cd to your project folder. Leave blank to start the service yourself."))
            .child(Checkbox::new("autostart-local").label("Start local service when SSH Tunnel Plus opens").checked(self.profile.local_autostart).on_change(cx.listener(|this, value, _, cx| { this.profile.local_autostart = *value; cx.notify(); })))
            .child(Checkbox::new("autostart-ssh").label("Connect SSH when SSH Tunnel Plus opens").checked(self.profile.autostart).on_change(cx.listener(|this, value, _, cx| { this.profile.autostart = *value; cx.notify(); })))
            .child(Checkbox::new("public-access").label("Allow public access on the SSH server").checked(self.profile.public).on_change(cx.listener(|this, value, _, cx| { this.profile.public = *value; cx.notify(); })))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(if self.profile.public { "Exposes your local service to the server’s network. Automatically enables GatewayPorts clientspecified on the server when permitted (still needs a firewall rule if one is active). Protect the service with authentication." } else { "Private by default: the remote port is accessible only from the SSH server, subject to the server’s GatewayPorts policy." }))
            .child(div().id("profile-error").test_support().role(Role::Status).aria_label(self.error.clone().unwrap_or_default()).text_sm().text_color(cx.theme().danger).children(self.error.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Settings, open, preferences, private_key_directory};
    use gpui_kit::{
        App, AppContext, TestAppContext, Window, component::Root, div, px, size,
        test::TestWindowExt,
    };

    fn fill(window: &mut Window, id: &'static str, value: &str, cx: &mut App) {
        window.click(id, cx);
        window.press("secondary-a", cx);
        window.input(value, cx);
    }

    #[test]
    fn private_key_picker_prefers_ssh_directory_and_falls_back_to_home() {
        let home =
            std::env::temp_dir().join(format!("ssh-tunnel-plus-key-picker-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        assert_eq!(private_key_directory(&home), home);
        let ssh = home.join(".ssh");
        std::fs::write(&ssh, "not a directory").unwrap();
        assert_eq!(private_key_directory(&home), home);
        std::fs::remove_file(&ssh).unwrap();
        std::fs::create_dir(&ssh).unwrap();
        assert_eq!(private_key_directory(&home), ssh);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui_kit::test]
    async fn startup_checkbox_defaults_on_saves_changes_and_preserves_invalid_settings(
        cx: &mut TestAppContext,
    ) {
        let directory = std::env::temp_dir().join(format!(
            "ssh-tunnel-plus-preferences-{}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("settings.json");
        Settings::default().save(&path).unwrap();
        // Simulate an already applied OS preference without changing this computer’s login items.
        let marker = directory.join("startup.json");
        crate::settings::write_json(&marker, &false).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Settings::default());
        });
        let handle = cx.open_window(size(px(1100.), px(760.)), |window, cx| {
            let content = cx.new(|_| Empty);
            Root::new(content, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            preferences(Some(path.clone()), window, cx);
            window.render_frame(cx);
            assert_eq!(window.find("start-at-login").checked(), Some(true));
            #[cfg(any(target_os = "macos", windows))]
            {
                assert_eq!(window.find("minimize-to-tray").checked(), Some(true));
                window.click("minimize-to-tray", cx);
                assert_eq!(window.find("minimize-to-tray").checked(), Some(false));
                assert!(!Settings::read(&path).unwrap().minimize_to_tray);
                assert!(!cx.global::<Settings>().minimize_to_tray);
                window.click("minimize-to-tray", cx);
                assert_eq!(window.find("minimize-to-tray").checked(), Some(true));
                assert!(Settings::read(&path).unwrap().minimize_to_tray);
            }
            window.click("start-at-login", cx);
            assert_eq!(window.find("start-at-login").checked(), Some(false));
            assert!(!Settings::read(&path).unwrap().start_at_login);
            assert!(!cx.global::<Settings>().start_at_login);
            crate::settings::write_json(&marker, &true).unwrap();
            for _ in 0..6 {
                if window.find("start-at-login").focused() == Some(true) {
                    break;
                }
                window.press("tab", cx);
            }
            assert_eq!(window.find("start-at-login").focused(), Some(true));
            window.press("space", cx);
            assert_eq!(window.find("start-at-login").checked(), Some(true));
            assert!(Settings::read(&path).unwrap().start_at_login);
            std::fs::write(&path, "invalid JSON").unwrap();
            window.click("start-at-login", cx);
            assert_eq!(window.find("start-at-login").checked(), Some(true));
            #[cfg(any(target_os = "macos", windows))]
            {
                window.click("minimize-to-tray", cx);
                assert_eq!(window.find("minimize-to-tray").checked(), Some(true));
            }
            assert!(!window.find("startup-error").label().unwrap().is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid JSON");
            window.click("close-settings", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            preferences(None, window, cx);
            window.render_frame(cx);
            assert_eq!(window.find("start-at-login").disabled(), Some(true));
            window.click("start-at-login", cx);
            assert!(cx.global::<Settings>().start_at_login);
            #[cfg(any(target_os = "macos", windows))]
            {
                assert_eq!(window.find("minimize-to-tray").disabled(), Some(true));
                window.click("minimize-to-tray", cx);
                assert!(cx.global::<Settings>().minimize_to_tray);
            }
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("start-at-login").is_none());
        })
        .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[gpui_kit::test]
    async fn profile_form_validates_saves_and_preserves_on_cancel(cx: &mut TestAppContext) {
        let directory =
            std::env::temp_dir().join(format!("ssh-tunnel-plus-ui-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("settings.json");
        Settings::default().save(&path).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            cx.set_global(Settings::default());
        });
        let handle = cx.open_window(size(px(1100.), px(760.)), |window, cx| {
            let content = cx.new(|_| Empty);
            Root::new(content, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            open(path.clone(), None, |_, _| {}, window, cx);
            window.render_frame(cx);
            assert_eq!(window.find("autostart-ssh").checked(), Some(false));
            assert_eq!(window.find("autostart-local").checked(), Some(true));
            window.click("save-profile", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .find("profile-error")
                    .label()
                    .unwrap()
                    .contains("name")
            );
            fill(window, "tunnel-name", "Development", cx);
            fill(window, "ssh-server", "example.com", cx);
            fill(window, "ssh-user", "deploy", cx);
            fill(window, "remote-port", "70000", cx);
            window.click("save-profile", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .find("profile-error")
                    .label()
                    .unwrap()
                    .contains("65535")
            );
            fill(window, "remote-port", "8080", cx);
            fill(window, "local-command", "cd ~/my-app && npm start", cx);
            window.click("autostart-local", cx);
            window.click("autostart-ssh", cx);
            window.click("save-profile", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let saved = Settings::read(&path).unwrap();
        assert_eq!(saved.profiles.len(), 1);
        assert_eq!(saved.profiles[0].name, "Development");
        assert_eq!(saved.profiles[0].local_command, "cd ~/my-app && npm start");
        assert!(saved.profiles[0].autostart);
        assert!(!saved.profiles[0].local_autostart);
        cx.update_window(handle.into(), |_, window, cx| {
            open(
                path.clone(),
                Some(saved.profiles[0].clone()),
                |_, _| {},
                window,
                cx,
            );
            window.render_frame(cx);
            assert_eq!(window.find("autostart-ssh").checked(), Some(true));
            assert_eq!(window.find("autostart-local").checked(), Some(false));
            assert_eq!(
                window.find("local-command").value(),
                Some("cd ~/my-app && npm start")
            );
            fill(window, "tunnel-name", "Discarded", cx);
            fill(window, "local-command", "discarded command", cx);
            window.click("autostart-local", cx);
            window.click("autostart-ssh", cx);
            window.click("cancel-profile", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(Settings::read(&path).unwrap(), saved);
        std::fs::remove_dir_all(directory).unwrap();
    }

    struct Empty;
    impl gpui_kit::Render for Empty {
        fn render(
            &mut self,
            _: &mut Window,
            _: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            div()
        }
    }
}
