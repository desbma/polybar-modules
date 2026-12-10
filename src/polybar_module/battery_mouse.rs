use std::{error::Error, fs, result::Result, thread::sleep, time::Duration};

use crate::{markup, polybar_module::RenderablePolybarModule, theme};

pub(crate) struct BatteryMouseModule {}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct BatteryMouseModuleState {
    levels: Vec<(String, Option<u8>)>,
}

impl BatteryMouseModule {
    pub(crate) fn new() -> Self {
        Self {}
    }

    fn sysfs_capacity_level_to_prct(s: &str) -> Option<u8> {
        // See in kernel tree:
        // drivers/hid/hid-logitech-hidpp.c: hidpp_map_battery_level
        // drivers/power/supply/power_supply_sysfs.c: POWER_SUPPLY_CAPACITY_LEVEL_TEXT
        match s {
            "Full" => Some(100),
            "High" => Some(80),
            "Normal" => Some(60),
            "Low" => Some(30),
            "Critical" => Some(10),
            "Unknown" => None,
            v => unreachable!("Unexpected value: {v:?}"),
        }
    }
}

const ICON_MOUSE: &str = "󰍽";

impl RenderablePolybarModule for BatteryMouseModule {
    type State = BatteryMouseModuleState;

    fn wait_update(&mut self, prev_state: Option<&Self::State>) -> anyhow::Result<()> {
        if prev_state.is_some() {
            sleep(Duration::from_secs(5));
        }
        Ok(())
    }

    fn update(&mut self) -> Self::State {
        let levels: Vec<(String, Option<u8>)> =
            match glob::glob("/sys/class/power_supply/hidpp_battery_*") {
                Err(_) => vec![],
                Ok(g) => g
                    .filter_map(Result::ok)
                    .map(|p| {
                        // Parse capacity
                        let capacity_filepath = p.clone().join("capacity");
                        log::trace!("{capacity_filepath:?}");
                        let capacity = if let Ok(s) = fs::read_to_string(&capacity_filepath) {
                            Some(s.trim_end().parse::<u8>()?)
                        } else {
                            let capacity_level_filepath = p.clone().join("capacity_level");
                            log::trace!("{capacity_level_filepath:?}");
                            let capacity_level_str = fs::read_to_string(&capacity_level_filepath)?
                                .trim_end()
                                .to_owned();
                            Self::sysfs_capacity_level_to_prct(&capacity_level_str)
                        };

                        // Parse model name
                        let name_filepath = p.join("model_name");
                        log::trace!("{name_filepath:?}");
                        let mut name_str = fs::read_to_string(&name_filepath)?;
                        name_str = theme::shorten_model_name(name_str.trim_end());

                        Ok((name_str, capacity))
                    })
                    .filter_map(|d: Result<(String, Option<u8>), Box<dyn Error>>| d.ok())
                    .collect(),
            };

        BatteryMouseModuleState { levels }
    }

    fn render(&self, state: &Self::State) -> String {
        let mut fragments: Vec<String> = Vec::new();
        if !state.levels.is_empty() {
            fragments.push(
                markup::Markup::new(ICON_MOUSE)
                    .fg(theme::Color::MainIcon)
                    .into_string(),
            );
            for (name, level) in &state.levels {
                fragments.push(match level {
                    Some(level) => {
                        let mut markup = markup::Markup::new(format!("{name} {level}%"));
                        if level < &40 {
                            markup = markup.fg(theme::Color::Attention);
                        } else if level < &50 {
                            markup = markup.fg(theme::Color::Notice);
                        }
                        markup.into_string()
                    }
                    None => format!("{name} ?"),
                });
            }
        }
        fragments.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render() {
        let module = BatteryMouseModule::new();

        let levels = vec![
            ("m0".to_owned(), Some(100)),
            ("m1".to_owned(), Some(50)),
            ("m2".to_owned(), Some(49)),
            ("m3".to_owned(), Some(30)),
            ("m4".to_owned(), Some(29)),
            ("m5".to_owned(), Some(5)),
            ("m6".to_owned(), None),
        ];
        let state = BatteryMouseModuleState { levels };
        assert_eq!(
            module.render(&state),
            "%{F#f1e9d2}󰍽%{F-} m0 100% m1 50% %{F#ac8300}m2 49%%{F-} %{F#d56500}m3 30%%{F-} %{F#d56500}m4 29%%{F-} %{F#d56500}m5 5%%{F-} m6 ?"
        );
    }
}
