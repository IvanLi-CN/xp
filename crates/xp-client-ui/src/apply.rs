//! Applies a credential-free [`SessionView`] snapshot into Slint models and tray items.

use crate::controller::UiFilterState;
use crate::platform::VlanSubnetHostState;
use crate::{
    GroupMemberItem, LocalInboundItem, MainWindow, PolicyGroupItem, QuotaLimitItem,
    RuleDiagnosticItem, RuleProviderItem, RuleRowItem, SyntaxChipItem, VirtualLanItem,
    VirtualLanSubnetItem,
};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use xp_client::config::ClientIngressMode;
use xp_client::routing::RoutingMode;
use xp_client::session_view::SessionView;

/// Applies a [`SessionView`] snapshot directly into a Slint `MainWindow`.
pub fn apply_view_to_window(win: &MainWindow, view: &SessionView, state: &mut UiFilterState) {
    if !state.initialized_screen {
        state.initialized_screen = true;
        if !view.has_endpoints && view.virtual_lans.is_empty() {
            win.set_active_screen("onboard".into());
        }
    }
    if !state.initialized_expansion {
        state.initialized_expansion = true;
        if let Some(first) = view.groups.first() {
            state.expanded_groups.insert(first.name.clone());
        }
    }

    let down_delta = view
        .metrics
        .bytes_to_lan
        .saturating_sub(state.last_bytes_down);
    let up_delta = view
        .metrics
        .bytes_from_lan
        .saturating_sub(state.last_bytes_up);
    state.last_bytes_down = view.metrics.bytes_to_lan;
    state.last_bytes_up = view.metrics.bytes_from_lan;

    let mode_str = match view.routing_mode {
        RoutingMode::Rule => "rule",
        RoutingMode::Global => "global",
        RoutingMode::Direct => "direct",
    };
    let mode_label = match view.routing_mode {
        RoutingMode::Rule => "规则分流",
        RoutingMode::Global => "全局代理",
        RoutingMode::Direct => "全部直连",
    };
    let mode_desc = match view.routing_mode {
        RoutingMode::Rule => "按本地前置规则与订阅规则顺序匹配（未命中走 DIRECT）",
        RoutingMode::Global => "全部 TCP 流量交由 GLOBAL 策略组选定出口",
        RoutingMode::Direct => "全部流量直接出站，不经过策略组与隧道",
    };
    let uptime = format_duration(view.connected_seconds);
    let hero_title = if view.connecting {
        "连接中…"
    } else if view.connected {
        "已连接"
    } else {
        "未连接"
    };
    let hero_sub = if view.connecting {
        "正在切换本机网络配置".to_owned()
    } else if view.connected {
        format!("{mode_label} · 已运行 {uptime}")
    } else {
        "点击开启代理连接".to_owned()
    };

    win.set_app_version(view.version.into());
    win.set_profile_label(view.profile.name().into());
    win.set_runtime_summary(
        format!(
            "连接：{} 活跃 / {} 累计 · DNS：{} 查询 / {} 丢弃",
            view.metrics.connections_active,
            view.metrics.connections_total,
            view.metrics.dns_queries,
            view.metrics.dns_dropped
        )
        .into(),
    );
    win.set_connected(view.connected);
    win.set_connecting(view.connecting);
    win.set_uptime_text(uptime.into());
    win.set_hero_title(hero_title.into());
    win.set_hero_sub(hero_sub.into());
    win.set_speed_down_text(format_rate(down_delta).into());
    win.set_speed_up_text(format_rate(up_delta).into());
    win.set_routing_mode(mode_str.into());
    win.set_mode_desc(mode_desc.into());
    win.set_groups_title(view.primary_group_title.clone().into());
    win.set_groups_meta(view.primary_group_meta.clone().into());
    win.set_entry_latency_text(view.primary_latency_text.clone().into());
    win.set_entry_latency_med(view.primary_latency_med);
    win.set_entry_has_latency(view.primary_has_latency);
    win.set_rules_summary(view.rules_summary.clone().into());
    win.set_tun_enabled(view.ingress_mode == ClientIngressMode::Tun);
    win.set_ingress_sub(
        if view.ingress_mode == ClientIngressMode::Tun {
            "已开启 TUN 虚拟网卡 · 接管终端与全应用"
        } else {
            "当前为系统代理 · 免提权"
        }
        .into(),
    );
    win.set_show_recovery_banner(state.show_recovery_banner);
    win.set_recovery_text(state.recovery_text.clone().into());
    win.set_recovery_action(state.recovery_action.clone().into());
    win.set_has_endpoints(view.has_endpoints);

    apply_groups_and_rules(win, view, state);
    apply_virtual_lans_state(win, view, state);
    apply_settings_state(win, view, state);
}

fn apply_virtual_lans_state(win: &MainWindow, view: &SessionView, state: &UiFilterState) {
    win.set_vlans_summary(view.vlans_summary.clone().into());
    win.set_any_vlan_connected(view.any_vlan_connected);
    let pubkey = state
        .vlan_overlay
        .peer_public_key
        .as_deref()
        .or(view.vlan_peer_public_key.as_deref())
        .unwrap_or("");
    win.set_vlan_peer_pubkey(pubkey.into());
    win.set_vlan_key_error(
        state
            .vlan_overlay
            .key_error
            .clone()
            .unwrap_or_default()
            .into(),
    );
    match &state.pending_vlan_conflict {
        Some(conflict) => {
            win.set_has_vlan_conflict(true);
            win.set_vlan_conflict_message(conflict.message().into());
        }
        None => {
            win.set_has_vlan_conflict(false);
            win.set_vlan_conflict_message("".into());
        }
    }
    let items: Vec<VirtualLanItem> = view
        .virtual_lans
        .iter()
        .map(|vlan| {
            let subnets: Vec<VirtualLanSubnetItem> = vlan
                .subnets
                .iter()
                .map(|sub| {
                    let key = (vlan.vlan_id.clone(), sub.cidr.clone());
                    let (badge, tone) = match state.vlan_overlay.subnet_states.get(&key) {
                        Some(VlanSubnetHostState::Mounted) => ("已挂载", "ok"),
                        Some(VlanSubnetHostState::SuspendedLocalOverlap) => {
                            ("本地重叠已避让", "warn")
                        }
                        Some(VlanSubnetHostState::CrossVlanConflict) => ("跨专网冲突", "danger"),
                        Some(VlanSubnetHostState::Unmounted) => ("", "muted"),
                        None if vlan.enabled && sub.mounted => ("待挂载", "muted"),
                        None => ("", "muted"),
                    };
                    VirtualLanSubnetItem {
                        cidr: sub.cidr.clone().into(),
                        label: sub.label.clone().into(),
                        is_virtual: sub.is_virtual,
                        mounted: sub.mounted,
                        state_badge: badge.into(),
                        state_tone: tone.into(),
                    }
                })
                .collect();
            let detail = state
                .vlan_overlay
                .vlan_errors
                .get(&vlan.vlan_id)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| vlan.status_detail.clone());
            VirtualLanItem {
                vlan_id: vlan.vlan_id.clone().into(),
                name: vlan.name.clone().into(),
                enabled: vlan.enabled,
                status_label: vlan.status_label.clone().into(),
                status_tone: vlan.status_tone.clone().into(),
                status_detail: detail.into(),
                virtual_ips_text: vlan.virtual_ips_text.clone().into(),
                hub_meta: vlan.hub_meta.clone().into(),
                subnets: ModelRc::from(Rc::new(VecModel::from(subnets))),
            }
        })
        .collect();
    win.set_vlans(ModelRc::from(Rc::new(VecModel::from(items))));
}

fn apply_groups_and_rules(win: &MainWindow, view: &SessionView, state: &UiFilterState) {
    let gq = state.group_query.trim().to_ascii_lowercase();
    let mut displayed: Vec<&xp_client::session_view::PolicyGroupView> =
        view.groups.iter().collect();
    if state.show_hidden_groups {
        displayed.extend(view.hidden_groups.iter());
        displayed.sort_by_key(|g| g.order_index);
    }
    let mut group_items = Vec::new();
    for g in &displayed {
        let members: Vec<GroupMemberItem> = g
            .members
            .iter()
            .filter(|m| {
                gq.is_empty()
                    || g.name.to_ascii_lowercase().contains(&gq)
                    || m.name.to_ascii_lowercase().contains(&gq)
                    || m.meta.to_ascii_lowercase().contains(&gq)
            })
            .map(|m| GroupMemberItem {
                name: m.name.clone().into(),
                raw_id: m.raw_id.clone().into(),
                meta: m.meta.clone().into(),
                latency_text: m.latency_text.clone().into(),
                latency_med: m.latency_med,
                has_latency: m.has_latency,
                selected: m.selected,
                locked: m.locked,
                dry_run_selected: m.dry_run_selected,
            })
            .collect();
        if !gq.is_empty() && !g.name.to_ascii_lowercase().contains(&gq) && members.is_empty() {
            continue;
        }
        let expanded = !gq.is_empty() || state.expanded_groups.contains(&g.name);
        group_items.push(PolicyGroupItem {
            name: g.name.clone().into(),
            kind_label: g.kind_label.clone().into(),
            is_select: g.is_select,
            is_dynamic: g.is_dynamic,
            is_global_active: g.is_global_active,
            hidden: g.hidden,
            locked: g.locked,
            dry_run_text: g.dry_run_text.clone().into(),
            expanded,
            resolution_text: g.resolution_text.clone().into(),
            latency_text: g.latency_text.clone().into(),
            latency_med: g.latency_med,
            has_latency: g.has_latency,
            auto_note: g.auto_note.clone().into(),
            members: ModelRc::from(Rc::new(VecModel::from(members))),
        });
    }
    let all_open = !displayed.is_empty()
        && displayed
            .iter()
            .all(|g| state.expanded_groups.contains(&g.name));
    let has_named_groups =
        view.groups.iter().any(|g| g.name != "GLOBAL") || !view.hidden_groups.is_empty();
    win.set_show_hidden_groups(state.show_hidden_groups);
    win.set_hidden_group_count(view.hidden_groups.len() as i32);
    win.set_all_groups_expanded(all_open);
    win.set_groups_hint(
        if view.routing_mode == RoutingMode::Global {
            "当前为全局代理模式：所有流量优先经过顶部 GLOBAL 策略组。"
        } else if view.routing_mode == RoutingMode::Direct {
            "当前为全部直连模式：此处修改会在切回规则或全局后生效。"
        } else if view.is_mihomo_feed || has_named_groups {
            "点击 Select 组成员立即切换；动态组可锁定成员，锁定后探测与回退仅演练不切流。"
        } else {
            "当前配置未包含命名策略组，仅提供内置 GLOBAL 组切换节点。"
        }
        .into(),
    );
    win.set_groups(ModelRc::from(Rc::new(VecModel::from(group_items))));

    let rq = state.rule_query.trim().to_ascii_lowercase();
    let src_filter = state.rule_source_filter.as_str();
    let rule_items: Vec<RuleRowItem> = view
        .rules
        .iter()
        .filter(|r| {
            let src_ok = match src_filter {
                "local" => r.is_local,
                "subscription" => !r.is_local,
                _ => true,
            };
            if !src_ok {
                return false;
            }
            if rq.is_empty() {
                return true;
            }
            r.rule_type.to_ascii_lowercase().contains(&rq)
                || r.payload.to_ascii_lowercase().contains(&rq)
                || r.target.to_ascii_lowercase().contains(&rq)
        })
        .map(|r| RuleRowItem {
            ordinal: r.ordinal as i32,
            source_label: r.source_label.clone().into(),
            is_local: r.is_local,
            rule_type: r.rule_type.clone().into(),
            payload: r.payload.clone().into(),
            sub_note: r.sub_note.clone().into(),
            flags: r.flags.clone().into(),
            target: r.target.clone().into(),
            target_kind: r.target_kind.clone().into(),
            shadowed: r.shadowed,
        })
        .collect();
    win.set_rules_head_meta(view.rules_head_meta.clone().into());
    win.set_chain_count_text(format!("显示 {} 条", rule_items.len()).into());
    win.set_shadow_warning(
        match view.local_match_line {
            Some(line) if view.is_mihomo_feed => {
                format!("本地规则第 {line} 行含 MATCH，后续订阅规则已被遮蔽不会命中。")
            }
            _ => String::new(),
        }
        .into(),
    );
    let diags: Vec<RuleDiagnosticItem> = view
        .diagnostics
        .iter()
        .map(|d| RuleDiagnosticItem {
            source: d.source.clone().into(),
            line: d.line as i32,
            reason: d.reason.clone().into(),
        })
        .collect();
    win.set_diagnostics(ModelRc::from(Rc::new(VecModel::from(diags))));
    win.set_rules(ModelRc::from(Rc::new(VecModel::from(rule_items))));
    win.set_show_implicit_tail(!view.has_match_rule && rq.is_empty() && src_filter != "local");

    let target_chips: Vec<SharedString> = view.target_chips.iter().map(Into::into).collect();
    win.set_target_chips(ModelRc::from(Rc::new(VecModel::from(target_chips))));
    let syn_chips: Vec<SyntaxChipItem> = view
        .syntax_chips
        .iter()
        .map(|c| SyntaxChipItem {
            label: c.label.clone().into(),
            snippet: c.snippet.clone().into(),
        })
        .collect();
    win.set_syntax_chips(ModelRc::from(Rc::new(VecModel::from(syn_chips))));
    if let Some(draft) = &state.draft_raw_rules {
        win.set_raw_rules_text(draft.clone().into());
    } else {
        win.set_raw_rules_text(view.local_rules_text.clone().into());
    }
    win.set_editor_error(state.editor_error.clone().into());

    let providers: Vec<RuleProviderItem> = view
        .providers
        .iter()
        .map(|p| RuleProviderItem {
            name: p.name.clone().into(),
            behavior: p.behavior.clone().into(),
            entries: p.entries as i32,
            ref_count: p.ref_count as i32,
        })
        .collect();
    win.set_sets_summary(
        if !view.providers.is_empty() || !view.geoip_codes.is_empty() {
            format!(
                "已加载 {} 个规则集与 {} 个 GeoIP 表。",
                view.providers.len(),
                view.geoip_codes.len()
            )
        } else if view.is_mihomo_feed {
            format!(
                "已随 Mihomo 订阅加载 {} 个规则集与 {} 个 GeoIP 表。",
                view.providers.len(),
                view.geoip_codes.len()
            )
        } else {
            "当前源不携带 rule-providers。".to_owned()
        }
        .into(),
    );
    win.set_providers(ModelRc::from(Rc::new(VecModel::from(providers))));
    let geos: Vec<SharedString> = view.geoip_codes.iter().map(Into::into).collect();
    win.set_geoip_codes(ModelRc::from(Rc::new(VecModel::from(geos))));
}

fn apply_settings_state(win: &MainWindow, view: &SessionView, state: &mut UiFilterState) {
    win.set_subscription_title(view.subscription_title.clone().into());
    win.set_subscription_meta(view.subscription_meta.clone().into());
    win.set_subscription_url_masked(view.subscription_url_masked.clone().into());
    win.set_sync_error(view.last_sync_error.clone().unwrap_or_default().into());
    win.set_has_quota(view.has_quota);
    let quota_items: Vec<QuotaLimitItem> = view
        .quota_limits
        .iter()
        .map(|q| QuotaLimitItem {
            node_id: q.node_id.clone().into(),
            limit_text: q.limit_text.clone().into(),
            reset_text: q.reset_text.clone().into(),
        })
        .collect();
    win.set_quota_limits(ModelRc::from(Rc::new(VecModel::from(quota_items))));
    let local_inbound_items: Vec<LocalInboundItem> = view
        .local_inbounds
        .iter()
        .map(|entry| LocalInboundItem {
            key: entry.key.clone().into(),
            label: entry.label.clone().into(),
            enabled: entry.enabled,
            port_text: entry.port_text.clone().into(),
            available: entry.available,
            status_text: entry.status_text.clone().into(),
            status_tone: entry.status_tone.clone().into(),
            error_text: entry.error_text.clone().into(),
            listening_addr: entry.listening_addr.clone().into(),
        })
        .collect();
    let local_inbounds_model = win.get_local_inbounds();
    if let Some(model) = local_inbounds_model
        .as_any()
        .downcast_ref::<VecModel<LocalInboundItem>>()
    {
        if model.row_count() == local_inbound_items.len() {
            for (index, item) in local_inbound_items.into_iter().enumerate() {
                if model.row_data(index).as_ref() != Some(&item) {
                    model.set_row_data(index, item);
                }
            }
        } else {
            model.set_vec(local_inbound_items);
        }
    } else {
        win.set_local_inbounds(ModelRc::from(Rc::new(VecModel::from(local_inbound_items))));
    }
    win.set_allow_lan(view.allow_lan);
    let editing_key = win.get_local_inbound_editing_key();
    if !editing_key.is_empty()
        && !view
            .local_inbounds
            .iter()
            .any(|entry| entry.key == editing_key.as_str())
    {
        win.set_local_inbound_editing_key("".into());
        win.set_local_inbound_port_draft("".into());
    }
    state.close_to_tray = view.close_to_tray;
    state.hide_dock_icon = view.hide_dock_icon;
    state.launch_at_login = view.launch_at_login;
    state.low_memory_hard = view.low_memory_hard;
    if win.get_theme_mode().as_str() != view.theme_mode {
        win.set_theme_mode(view.theme_mode.clone().into());
    }
    win.set_close_to_tray(view.close_to_tray);
    win.set_hide_dock_icon(view.hide_dock_icon);
    win.set_launch_at_login(view.launch_at_login);
    win.set_low_memory_hard(view.low_memory_hard);
    win.set_disallowed_app_count(view.disallowed_apps.len() as i32);
    if !state.initialized_disallowed_draft {
        state.initialized_disallowed_draft = true;
        win.set_disallowed_apps_draft(view.disallowed_apps.join(", ").into());
    }
    let mixed_bind = if view.allow_lan {
        format!("0.0.0.0:{}", view.mixed_listen.port())
    } else {
        view.mixed_listen.to_string()
    };
    win.set_mixed_listen_port_text(view.mixed_listen.port().to_string().into());
    let (mixed_status, mixed_tone) = if view.connecting {
        ("连接中".to_owned(), "warn")
    } else if !view.connected {
        ("未连接".to_owned(), "muted")
    } else if view.ingress_mode == ClientIngressMode::Tun {
        ("TUN 模式".to_owned(), "muted")
    } else {
        (format!("监听中 · {mixed_bind}"), "ok")
    };
    win.set_mixed_listen_status_text(mixed_status.into());
    win.set_mixed_listen_status_tone(mixed_tone.into());
    win.set_onboard_error(state.onboard_error.clone().into());
    win.set_onboard_busy(state.onboard_busy);
}

#[cfg(not(target_os = "android"))]
pub fn apply_view_to_tray(tray: &crate::AppTray, view: &SessionView) {
    let mode_str = match view.routing_mode {
        RoutingMode::Rule => "rule",
        RoutingMode::Global => "global",
        RoutingMode::Direct => "direct",
    };
    let status = if view.connecting {
        "连接中…"
    } else if view.connected {
        "已连接"
    } else {
        "未连接"
    };
    let want_tun = view.ingress_mode == ClientIngressMode::Tun;
    tray.set_status_label(status.into());
    tray.set_connected(view.connected);
    tray.set_connecting(view.connecting);
    // Toggle through a transient value so native macOS CheckMenuItem checkmarks resync
    // when a click flips the OS widget before a failed or pending switch keeps the old value.
    tray.set_routing_mode("".into());
    tray.set_routing_mode(mode_str.into());
    tray.set_tun_enabled(!want_tun);
    tray.set_tun_enabled(want_tun);
    tray.set_route_summary(view.primary_group_meta.clone().into());
    tray.set_rules_summary(view.rules_head_meta.clone().into());
    tray.set_vlans_summary(view.vlans_summary.clone().into());
    tray.set_tray_icon(crate::icon::tray_icon_image(view.connected));
}

fn format_duration(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn format_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec >= 1024 * 1024 {
        format!("{:.1} MB/s", bytes_per_sec as f64 / (1024.0 * 1024.0))
    } else if bytes_per_sec >= 1024 {
        format!("{} KB/s", bytes_per_sec / 1024)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}
