use std::collections::HashMap;

use share_type_public::{GameParam, GameParamRange, settings::GameParamEnum};
use ws_common::GameSettings;

pub fn build_holdem_settings() -> (GameSettings, HashMap<String, GameParam>) {
    let params: HashMap<String, GameParam> = [
        (
            "removed_ranks".into(),
            GameParam::Enum(GameParamEnum {
                default: 0,
                options: [
                    "full", "drop_2", "drop_2_3", "drop_2_4", "drop_2_5", "drop_2_6", "drop_2_7",
                    "drop_2_8", "drop_2_9",
                ]
                .map(String::from)
                .to_vec(),
            }),
        ),
        (
            "initial_chips".into(),
            GameParam::Range(GameParamRange {
                default: 1000,
                min: 200,
                max: 10000,
            }),
        ),
        (
            "small_blind".into(),
            GameParam::Range(GameParamRange {
                default: 5,
                min: 1,
                max: 500,
            }),
        ),
        (
            "big_blind".into(),
            GameParam::Range(GameParamRange {
                default: 10,
                min: 2,
                max: 1000,
            }),
        ),
        (
            "settlement_time".into(),
            GameParam::Range(GameParamRange {
                default: 5,
                min: 1,
                max: 30,
            }),
        ),
    ]
    .into_iter()
    .collect();

    let mut settings = GameSettings::new(2, 8);
    for (key, param) in &params {
        let default = match param {
            GameParam::Range(range) => range.default,
            GameParam::Enum(choice) => choice.default as i32,
        };
        settings.values.insert(key.clone(), default);
    }
    (settings, params)
}
