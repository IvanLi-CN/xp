use super::SubscriptionError;

pub(super) const MIHOMO_XP_OPTIONS_KEY: &str = "x-xp";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MihomoRenderOptions {
    pub(super) include_region_groups: bool,
}

impl Default for MihomoRenderOptions {
    fn default() -> Self {
        Self {
            include_region_groups: true,
        }
    }
}

fn parse_mihomo_render_options_value(
    value: &serde_yaml::Value,
) -> Result<MihomoRenderOptions, SubscriptionError> {
    let serde_yaml::Value::Mapping(map) = value else {
        return Err(SubscriptionError::MihomoInvalidXpOptions {
            reason: "x-xp must be a mapping".to_string(),
        });
    };

    let mut options = MihomoRenderOptions::default();
    for (key, val) in map {
        let Some(key_str) = key.as_str() else {
            return Err(SubscriptionError::MihomoInvalidXpOptions {
                reason: "x-xp keys must be strings".to_string(),
            });
        };
        match key_str {
            "region-groups" => {
                let serde_yaml::Value::Bool(enabled) = val else {
                    return Err(SubscriptionError::MihomoInvalidXpOptions {
                        reason: "x-xp.region-groups must be a boolean".to_string(),
                    });
                };
                options.include_region_groups = *enabled;
            }
            other => {
                return Err(SubscriptionError::MihomoInvalidXpOptions {
                    reason: format!("unknown x-xp key: {other}"),
                });
            }
        }
    }
    Ok(options)
}

pub(crate) fn validate_mihomo_render_options(
    root: &serde_yaml::Mapping,
) -> Result<(), SubscriptionError> {
    let key = serde_yaml::Value::String(MIHOMO_XP_OPTIONS_KEY.to_string());
    if let Some(value) = root.get(&key) {
        parse_mihomo_render_options_value(value)?;
    }
    Ok(())
}

pub(super) fn take_mihomo_render_options(
    root: &mut serde_yaml::Mapping,
) -> Result<MihomoRenderOptions, SubscriptionError> {
    let key = serde_yaml::Value::String(MIHOMO_XP_OPTIONS_KEY.to_string());
    let Some(value) = root.shift_remove(&key) else {
        return Ok(MihomoRenderOptions::default());
    };
    parse_mihomo_render_options_value(&value)
}

pub(super) fn parse_mixin_mapping(input: &str) -> Result<serde_yaml::Mapping, SubscriptionError> {
    let root: serde_yaml::Value =
        serde_yaml::from_str(input).map_err(|e| SubscriptionError::MihomoMixinParse {
            reason: e.to_string(),
        })?;
    let serde_yaml::Value::Mapping(map) = root else {
        return Err(SubscriptionError::MihomoMixinRootNotMapping);
    };
    Ok(map)
}

pub(super) fn parse_extra_proxies_yaml(
    input: &str,
) -> Result<Vec<serde_yaml::Value>, SubscriptionError> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }

    let root: serde_yaml::Value =
        serde_yaml::from_str(input).map_err(|e| SubscriptionError::MihomoExtraProxiesParse {
            reason: e.to_string(),
        })?;
    let serde_yaml::Value::Sequence(list) = root else {
        return Err(SubscriptionError::MihomoExtraProxiesRootNotSequence);
    };
    Ok(list)
}

pub(super) fn parse_extra_proxy_providers_yaml(
    input: &str,
) -> Result<serde_yaml::Mapping, SubscriptionError> {
    if input.trim().is_empty() {
        return Ok(serde_yaml::Mapping::new());
    }

    let root: serde_yaml::Value = serde_yaml::from_str(input).map_err(|e| {
        SubscriptionError::MihomoExtraProxyProvidersParse {
            reason: e.to_string(),
        }
    })?;
    let serde_yaml::Value::Mapping(map) = root else {
        return Err(SubscriptionError::MihomoExtraProxyProvidersRootNotMapping);
    };
    Ok(map)
}

pub(super) fn take_mihomo_proxies_field(
    root: &mut serde_yaml::Mapping,
) -> Result<Vec<serde_yaml::Value>, SubscriptionError> {
    match root.remove(serde_yaml::Value::String("proxies".to_string())) {
        None => Ok(Vec::new()),
        Some(serde_yaml::Value::Sequence(list)) => Ok(list),
        Some(_) => Err(SubscriptionError::MihomoExtraProxiesRootNotSequence),
    }
}

pub(super) fn take_mihomo_proxy_providers_field(
    root: &mut serde_yaml::Mapping,
) -> Result<serde_yaml::Mapping, SubscriptionError> {
    match root.remove(serde_yaml::Value::String("proxy-providers".to_string())) {
        None => Ok(serde_yaml::Mapping::new()),
        Some(serde_yaml::Value::Mapping(map)) => Ok(map),
        Some(_) => Err(SubscriptionError::MihomoExtraProxyProvidersRootNotMapping),
    }
}
