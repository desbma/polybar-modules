use std::{
    collections::HashMap,
    io::{BufRead as _, BufReader},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    str::FromStr as _,
    sync::LazyLock,
};

use anyhow::Context as _;

use crate::{markup, polybar_module::RenderablePolybarModule, theme};

pub(crate) struct BluetoothModule {
    bluetoothctl_program: PathBuf,
    device_whitelist_addrs: Vec<macaddr::MacAddr6>,
    controller: Option<BluetoothController>,
    bluetoothctl_child: Child,
    bluetoothctl_stdout: BufReader<ChildStdout>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BluetoothDevice {
    connected: bool,
    name: String,
    addr: macaddr::MacAddr6,
}

struct BluetoothController {
    powered: bool,
    addr: macaddr::MacAddr6,
    devices: HashMap<macaddr::MacAddr6, BluetoothDevice>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct BluetoothModuleState {
    controller_powered: bool,
    devices: Vec<BluetoothDevice>,
}

static CONTROLER_HEADER_REGEX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new("^Controller (([A-F0-9]{2}:){5}[A-F0-9]{2}) ").unwrap());

impl BluetoothModule {
    pub(crate) fn new(device_whitelist_addrs: Vec<macaddr::MacAddr6>) -> anyhow::Result<Self> {
        Self::new_with_bluetoothctl(device_whitelist_addrs, PathBuf::from("bluetoothctl"))
    }

    fn new_with_bluetoothctl(
        device_whitelist_addrs: Vec<macaddr::MacAddr6>,
        bluetoothctl_program: PathBuf,
    ) -> anyhow::Result<Self> {
        let mut bluetoothctl_child = Command::new(&bluetoothctl_program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let bluetoothctl_stdout = BufReader::new(bluetoothctl_child.stdout.take().unwrap());

        let mut module = Self {
            bluetoothctl_program,
            device_whitelist_addrs,
            controller: None,
            bluetoothctl_child,
            bluetoothctl_stdout,
        };
        module.probe()?;
        Ok(module)
    }

    fn bluetoothcl_cmd(&self, args: &[&str]) -> anyhow::Result<String> {
        let output = Command::new(&self.bluetoothctl_program)
            .args(args)
            .stderr(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        output.status.exit_ok().with_context(|| {
            format!(
                "bluetoothctl {args} exited with error: {stdout}",
                args = args.join(" "),
                stdout = stdout.trim_end()
            )
        })?;

        Ok(stdout)
    }

    fn controller_listed(&self) -> anyhow::Result<bool> {
        Ok(self
            .bluetoothcl_cmd(&["list"])?
            .lines()
            .any(|l| CONTROLER_HEADER_REGEX.is_match(l)))
    }

    fn probe(&mut self) -> anyhow::Result<()> {
        self.controller = match self.probe_controller() {
            Ok(controller) => controller,
            Err(err) if !self.controller_listed()? => {
                log::warn!("Controller removed while probing: {err:#}");
                None
            }
            Err(err) => return Err(err),
        };
        Ok(())
    }

    fn probe_controller(&self) -> anyhow::Result<Option<BluetoothController>> {
        if !self.controller_listed()? {
            log::warn!("No controller found");
            return Ok(None);
        }
        let show_output = self.bluetoothcl_cmd(&["show"])?;
        // TODO warn if more than one controller found
        let powered = parse_flag(&show_output, "\tPowered: ")
            .context("Unable to probe controller powered state")?;
        let addr = show_output
            .lines()
            .filter_map(|l| CONTROLER_HEADER_REGEX.captures(l))
            .map(|c| macaddr::MacAddr6::from_str(c.get(1).unwrap().as_str()))
            .next()
            .ok_or_else(|| anyhow::anyhow!("Unable to probe controller address"))??;

        log::debug!(
            "Controler {} powered: {}",
            addr,
            if powered { "YES" } else { "NO" },
        );
        Ok(Some(BluetoothController {
            powered,
            addr,
            devices: self.probe_devices()?,
        }))
    }

    fn probe_devices(&self) -> anyhow::Result<HashMap<macaddr::MacAddr6, BluetoothDevice>> {
        static KNOWN_DEVICE_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new("^Device (([A-F0-9]{2}:){5}[A-F0-9]{2}) (.*)$").unwrap()
        });
        let whitelist_addrs = &self.device_whitelist_addrs;
        let mut devices: HashMap<macaddr::MacAddr6, BluetoothDevice> = HashMap::new();
        for device_match in self
            .bluetoothcl_cmd(&["devices"])?
            .lines()
            .filter_map(|l| KNOWN_DEVICE_REGEX.captures(l))
        {
            let addr_str = device_match.get(1).unwrap().as_str();
            let addr = macaddr::MacAddr6::from_str(addr_str)?;
            if !whitelist_addrs.is_empty() && !whitelist_addrs.contains(&addr) {
                log::warn!("Ignoring device {addr} not in whitelist {whitelist_addrs:?}");
                continue;
            }
            let name = device_match.get(3).unwrap().as_str().to_owned();
            let connected =
                parse_flag(&self.bluetoothcl_cmd(&["info", addr_str])?, "\tConnected: ")
                    .context("Unable to probe device connected state")?;
            let device = BluetoothDevice {
                connected,
                name,
                addr,
            };

            log::debug!("New known device ({addr}): {device:?}");
            devices.insert(addr, device);
        }

        Ok(devices)
    }

    /// Apply a `bluetoothctl` event line to the module state, returning whether the state may have changed
    fn apply_event_line(&mut self, line: &str) -> anyhow::Result<bool> {
        static POWER_EVENT_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                "\\[CHG\\] Controller ((?:[A-F0-9]{2}:){5}[A-F0-9]{2}) Powered: (yes|no)$",
            )
            .unwrap()
        });
        static CONTROLLER_EVENT_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new("\\[(NEW|DEL)\\] Controller ((?:[A-F0-9]{2}:){5}[A-F0-9]{2}) ")
                .unwrap()
        });
        static CONNECT_EVENT_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                "\\[CHG\\] Device ((?:[A-F0-9]{2}:){5}[A-F0-9]{2}) Connected: (yes|no)$",
            )
            .unwrap()
        });

        if let Some(captures) = POWER_EVENT_REGEX.captures(line) {
            let (event, [addr, powered]) = captures.extract();
            log::debug!("Bluetooth event: {event}");
            let addr = addr.parse::<macaddr::MacAddr6>().unwrap();
            let powered = powered == "yes";

            if let Some(controller) = self.controller.as_mut().filter(|c| c.addr == addr) {
                controller.powered = powered;
                if !powered {
                    controller
                        .devices
                        .values_mut()
                        .for_each(|d| d.connected = false);
                }
                Ok(true)
            } else {
                log::warn!("Power event for unknown controller");
                Ok(false)
            }
        } else if let Some(captures) = CONTROLLER_EVENT_REGEX.captures(line) {
            let (event, [action, addr]) = captures.extract();
            log::debug!("Bluetooth event: {event}");
            let added = action == "NEW";
            let addr = addr.parse::<macaddr::MacAddr6>().unwrap();

            let current_addr = self.controller.as_ref().map(|c| c.addr);
            if (added && current_addr.is_none()) || (!added && current_addr == Some(addr)) {
                self.probe()?;
                Ok(true)
            } else {
                log::warn!("Ignoring event for other controller {addr}");
                Ok(false)
            }
        } else if let Some(captures) = CONNECT_EVENT_REGEX.captures(line) {
            let (event, [addr, connected]) = captures.extract();
            log::debug!("Bluetooth event: {event}");
            let addr = addr.parse::<macaddr::MacAddr6>().unwrap();
            let connected = connected == "yes";

            if let Some(device) = self
                .controller
                .as_mut()
                .and_then(|c| c.devices.get_mut(&addr))
            {
                device.connected = connected;
                Ok(true)
            } else {
                log::warn!("Ignoring event for unknown device {addr}");
                Ok(false)
            }
        } else {
            log::debug!("Ignored line: {line:?}");
            Ok(false)
        }
    }
}

/// Find the first line of `output` made of `prefix` followed by `yes` or `no`, and return that value
fn parse_flag(output: &str, prefix: &str) -> Option<bool> {
    output.lines().find_map(|l| match l.strip_prefix(prefix)? {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    })
}

impl Drop for BluetoothModule {
    #[expect(unused_must_use)]
    fn drop(&mut self) {
        self.bluetoothctl_child.kill();
    }
}

const ICON_BLUETOOTH_ENABLED: &str = "󰂯";
const ICON_BLUETOOTH_DISABLED: &str = "󰂲";

impl RenderablePolybarModule for BluetoothModule {
    type State = BluetoothModuleState;

    fn wait_update(&mut self, prev_state: Option<&Self::State>) -> anyhow::Result<()> {
        if prev_state.is_some() {
            let mut line = Vec::new();
            let mut state_may_have_changed = false;
            while !state_may_have_changed {
                // Read new data
                line.clear();
                let read_count = self.bluetoothctl_stdout.read_until(b'\n', &mut line)?;
                anyhow::ensure!(read_count > 0, "The bluetoothctl process exited");
                let read_buf = &strip_ansi_escapes::strip(&line);
                let read_str = String::from_utf8_lossy(read_buf);
                log::trace!("{read_count} bytes read: {read_str:?}");

                // Parse event line
                state_may_have_changed =
                    self.apply_event_line(read_str.trim_end_matches(['\r', '\n']))?;
            }
        }
        Ok(())
    }

    fn update(&mut self) -> Self::State {
        let powered_controller = self.controller.as_ref().filter(|c| c.powered);
        let mut devices: Vec<_> =
            powered_controller.map_or_default(|c| c.devices.values().cloned().collect());
        devices.sort_by_key(|d| d.name.clone());
        BluetoothModuleState {
            controller_powered: powered_controller.is_some(),
            devices,
        }
    }

    fn render(&self, state: &Self::State) -> String {
        let (icon, command) = if state.controller_powered {
            (ICON_BLUETOOTH_ENABLED, "bluetoothctl power off")
        } else {
            (ICON_BLUETOOTH_DISABLED, "bluetoothctl power on")
        };
        let mut fragments = vec![
            markup::Markup::new(icon)
                .fg(theme::Color::MainIcon)
                .action(markup::PolybarActionType::ClickLeft, command),
        ];
        for device in &state.devices {
            let name = theme::ellipsis(&theme::shorten_model_name(&device.name), Some(4));
            let mut device_markup = markup::Markup::new(name);
            if device.connected {
                device_markup = device_markup.underline(theme::Color::Foreground);
            }
            let action_markup = device_markup.action(
                markup::PolybarActionType::ClickLeft,
                format!(
                    "bluetoothctl {}connect {}",
                    if device.connected { "dis" } else { "" },
                    device.addr
                ),
            );
            fragments.push(action_markup);
        }
        fragments
            .into_iter()
            .map(markup::Markup::into_string)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg(test)]
#[expect(clippy::shadow_unrelated)]
mod tests {
    use std::{
        fs::{self, File},
        io::Write as _,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use super::*;

    /// Fake `bluetoothctl` whose controller state is set by marker files next to it: `controller` (present),
    /// `vanishing_controller` (listed once, then removed) or `broken_controller` (listed, but `show` fails)
    const FAKE_BLUETOOTHCTL_SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
case "$1" in
    '')
        exec cat
        ;;
    list)
        if [ -e "$dir/controller" ] || [ -e "$dir/broken_controller" ]; then
            echo 'Controller 01:02:03:04:05:06 host [default]'
        elif [ -e "$dir/vanishing_controller" ]; then
            rm "$dir/vanishing_controller"
            echo 'Controller 01:02:03:04:05:06 host [default]'
        fi
        ;;
    show)
        if [ ! -e "$dir/controller" ]; then
            echo 'No default controller available'
            exit 1
        fi
        echo 'Controller 01:02:03:04:05:06 (public)'
        printf '\tPowered: yes\n'
        ;;
    devices)
        echo 'Device 0A:0B:0C:0D:0E:0F D1'
        echo 'Device 0A:0B:0C:0D:0E:10 D2'
        ;;
    info)
        printf '\tConnected: no\n'
        ;;
esac
"#;

    /// Create a temporary directory holding a fake `bluetoothctl`
    fn fake_bluetoothctl_dir() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let filepath = dir.path().join("bluetoothctl");
        // Write from a child process, so processes forked by other test threads never inherit a write handle to the
        // script
        Command::new("sh")
            .args(["-c", r#"printf '%s' "$1" > "$0" && chmod 700 "$0""#])
            .arg(&filepath)
            .arg(FAKE_BLUETOOTHCTL_SCRIPT)
            .status()
            .unwrap()
            .exit_ok()
            .unwrap();
        dir
    }

    #[test]
    fn test_render() {
        let fake_dir = fake_bluetoothctl_dir();

        let module =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .unwrap();

        let state = BluetoothModuleState {
            controller_powered: false,
            devices: vec![],
        };
        assert_eq!(
            module.render(&state),
            "%{A1:bluetoothctl power on:}%{F#f1e9d2}󰂲%{F-}%{A}"
        );

        let state = BluetoothModuleState {
            controller_powered: true,
            devices: vec![],
        };
        assert_eq!(
            module.render(&state),
            "%{A1:bluetoothctl power off:}%{F#f1e9d2}󰂯%{F-}%{A}"
        );

        let state = BluetoothModuleState {
            controller_powered: true,
            devices: vec![
                BluetoothDevice {
                    connected: false,
                    name: "D1".to_owned(),
                    addr: macaddr::MacAddr6::from_str("01:02:03:04:05:06").unwrap(),
                },
                BluetoothDevice {
                    connected: true,
                    name: "D2".to_owned(),
                    addr: macaddr::MacAddr6::from_str("02:01:03:04:05:06").unwrap(),
                },
            ],
        };
        assert_eq!(
            module.render(&state),
            "%{A1:bluetoothctl power off:}%{F#f1e9d2}󰂯%{F-}%{A} %{A1:bluetoothctl connect 01\\:02\\:03\\:04\\:05\\:06:}D1%{A} %{A1:bluetoothctl disconnect 02\\:01\\:03\\:04\\:05\\:06:}%{u#8faaab}%{+u}D2%{-u}%{A}"
        );
    }

    #[test]
    fn test_controller_hotplug() {
        let fake_dir = fake_bluetoothctl_dir();
        let controller_marker = fake_dir.path().join("controller");

        let mut module = BluetoothModule::new_with_bluetoothctl(
            vec![macaddr::MacAddr6::from_str("0A:0B:0C:0D:0E:0F").unwrap()],
            fake_dir.path().join("bluetoothctl"),
        )
        .unwrap();
        let no_controller_state = BluetoothModuleState {
            controller_powered: false,
            devices: vec![],
        };
        assert_eq!(module.update(), no_controller_state);

        File::create(&controller_marker).unwrap();
        writeln!(
            module.bluetoothctl_child.stdin.as_mut().unwrap(),
            "[NEW] Controller 01:02:03:04:05:06 host [default]"
        )
        .unwrap();
        module.wait_update(Some(&no_controller_state)).unwrap();
        let state = module.update();
        assert_eq!(
            state,
            BluetoothModuleState {
                controller_powered: true,
                devices: vec![BluetoothDevice {
                    connected: false,
                    name: "D1".to_owned(),
                    addr: macaddr::MacAddr6::from_str("0A:0B:0C:0D:0E:0F").unwrap(),
                }],
            }
        );

        fs::remove_file(&controller_marker).unwrap();
        writeln!(
            module.bluetoothctl_child.stdin.as_mut().unwrap(),
            "[DEL] Controller 01:02:03:04:05:06 host [default]"
        )
        .unwrap();
        module.wait_update(Some(&state)).unwrap();
        assert_eq!(module.update(), no_controller_state);
    }

    #[test]
    fn test_controller_removed_while_probing() {
        let fake_dir = fake_bluetoothctl_dir();
        File::create(fake_dir.path().join("vanishing_controller")).unwrap();

        let mut module =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .unwrap();
        assert_eq!(
            module.update(),
            BluetoothModuleState {
                controller_powered: false,
                devices: vec![],
            }
        );
    }

    #[test]
    fn test_split_event_line() {
        let fake_dir = fake_bluetoothctl_dir();
        let mut module =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .unwrap();
        let state = module.update();
        let mut child_stdin = module.bluetoothctl_child.stdin.take().unwrap();
        File::create(fake_dir.path().join("controller")).unwrap();

        child_stdin.write_all(b"[NEW] Controller 01:02:03").unwrap();
        assert_eq!(
            module.bluetoothctl_stdout.fill_buf().unwrap(),
            b"[NEW] Controller 01:02:03"
        );
        let (state_sender, state_receiver) = mpsc::channel();
        thread::spawn(move || {
            module.wait_update(Some(&state)).unwrap();
            state_sender.send(module.update()).unwrap();
        });
        writeln!(child_stdin, ":04:05:06 host [default]").unwrap();
        assert_eq!(
            state_receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            BluetoothModuleState {
                controller_powered: true,
                devices: vec![
                    BluetoothDevice {
                        connected: false,
                        name: "D1".to_owned(),
                        addr: macaddr::MacAddr6::from_str("0A:0B:0C:0D:0E:0F").unwrap(),
                    },
                    BluetoothDevice {
                        connected: false,
                        name: "D2".to_owned(),
                        addr: macaddr::MacAddr6::from_str("0A:0B:0C:0D:0E:10").unwrap(),
                    },
                ],
            }
        );
    }

    #[test]
    fn test_child_exit() {
        let fake_dir = fake_bluetoothctl_dir();
        let mut module =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .unwrap();
        let state = module.update();
        drop(module.bluetoothctl_child.stdin.take());

        let (res_sender, res_receiver) = mpsc::channel();
        thread::spawn(move || {
            res_sender.send(module.wait_update(Some(&state))).unwrap();
        });
        let err = res_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        assert_eq!(format!("{err:#}"), "The bluetoothctl process exited");
    }

    #[test]
    fn test_hotplug_probe_error() {
        let fake_dir = fake_bluetoothctl_dir();
        let mut module =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .unwrap();
        let state = module.update();
        File::create(fake_dir.path().join("broken_controller")).unwrap();
        let mut child_stdin = module.bluetoothctl_child.stdin.take().unwrap();
        writeln!(
            child_stdin,
            "[NEW] Controller 01:02:03:04:05:06 host [default]"
        )
        .unwrap();
        drop(child_stdin);

        let err = module.wait_update(Some(&state)).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "bluetoothctl show exited with error: No default controller available: process exited unsuccessfully: exit status: 1"
        );
    }

    #[test]
    fn test_power_and_connection_events() {
        let fake_dir = fake_bluetoothctl_dir();
        File::create(fake_dir.path().join("controller")).unwrap();
        let d1_addr = macaddr::MacAddr6::from_str("0A:0B:0C:0D:0E:0F").unwrap();
        let mut module = BluetoothModule::new_with_bluetoothctl(
            vec![d1_addr],
            fake_dir.path().join("bluetoothctl"),
        )
        .unwrap();
        let disconnected_state = BluetoothModuleState {
            controller_powered: true,
            devices: vec![BluetoothDevice {
                connected: false,
                name: "D1".to_owned(),
                addr: d1_addr,
            }],
        };
        assert_eq!(module.update(), disconnected_state);
        let mut child_stdin = module.bluetoothctl_child.stdin.take().unwrap();

        writeln!(child_stdin, "[CHG] Device 0A:0B:0C:0D:0E:0F Connected: yes").unwrap();
        module.wait_update(Some(&disconnected_state)).unwrap();
        let connected_state = module.update();
        assert_eq!(
            connected_state,
            BluetoothModuleState {
                controller_powered: true,
                devices: vec![BluetoothDevice {
                    connected: true,
                    name: "D1".to_owned(),
                    addr: d1_addr,
                }],
            }
        );

        writeln!(
            child_stdin,
            "[CHG] Controller 01:02:03:04:05:06 Powered: no"
        )
        .unwrap();
        module.wait_update(Some(&connected_state)).unwrap();
        let unpowered_state = module.update();
        assert_eq!(
            unpowered_state,
            BluetoothModuleState {
                controller_powered: false,
                devices: vec![],
            }
        );

        writeln!(
            child_stdin,
            "[CHG] Controller 01:02:03:04:05:06 Powered: yes"
        )
        .unwrap();
        module.wait_update(Some(&unpowered_state)).unwrap();
        assert_eq!(module.update(), disconnected_state);
    }

    #[test]
    fn test_probe_error() {
        let fake_dir = fake_bluetoothctl_dir();
        File::create(fake_dir.path().join("broken_controller")).unwrap();

        let err =
            BluetoothModule::new_with_bluetoothctl(vec![], fake_dir.path().join("bluetoothctl"))
                .err()
                .unwrap();
        assert_eq!(
            format!("{err:#}"),
            "bluetoothctl show exited with error: No default controller available: process exited unsuccessfully: exit status: 1"
        );
    }
}
