use super::{model_of, sharing, AccountNames, ModelRc, SharedString, SharingUi, SharingView, PAGE_SIZE};
use jchtools_ui::{SharingNodeRow, SharingUsageRow};

pub(super) fn number(mut n: u64) -> String {
    // u64 最多 20 位十进制数字和 6 个分隔符。
    let mut bytes = [0; 26];
    let mut start = bytes.len();
    loop {
        for _ in 0..3 {
            start -= 1;
            bytes[start] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                return String::from_utf8_lossy(&bytes[start..]).into_owned();
            }
        }
        start -= 1;
        bytes[start] = b',';
    }
}

fn range_slot(range: i32) -> usize {
    usize::try_from(range.min(2)).unwrap_or_default()
}

struct UsageDetail {
    page: usize,
    pages: usize,
    count: usize,
    totals: sharing::Totals,
    rows: Vec<SharingUsageRow>,
}

fn usage_detail(range: &sharing::RangeData, contribution: bool, page: usize) -> UsageDetail {
    let entries = if contribution {
        &range.nodes
    } else {
        &range.employees
    };
    let count = entries.len();
    let pages = count.div_ceil(PAGE_SIZE);
    let page = page.min(pages.saturating_sub(1));
    let start = page * PAGE_SIZE;
    let mut totals = sharing::Totals::default();
    for row in entries {
        totals.input += row.tokens.input;
        totals.output += row.tokens.output;
        totals.total += row.tokens.total;
    }
    let rows = entries[start..(start + PAGE_SIZE).min(count)]
        .iter()
        .map(|row| SharingUsageRow {
            name: if contribution {
                row.ip.as_str()
            } else {
                row.id.as_str()
            }
            .into(),
            login: if contribution {
                sample(&row.login)
            } else {
                SharedString::default()
            },
            id: if contribution { row.id.as_str() } else { "" }.into(),
            input: number(row.tokens.input).into(),
            output: number(row.tokens.output).into(),
            total: number(row.tokens.total).into(),
        })
        .collect();
    UsageDetail {
        page,
        pages,
        count,
        totals,
        rows,
    }
}

fn label_account(value: &mut SharedString, names: &AccountNames) {
    if names.is_empty() {
        return;
    }
    let name = names.get(&value.to_ascii_lowercase());
    if let Some(label) = sharing::allowlist::person_label(value.as_str(), name.map(String::as_str)) {
        *value = label.into();
    }
}

impl SharingUi {
    pub(super) fn present_usage(&mut self, view: &impl SharingView) {
        let Some(snapshot) = &self.usage else {
            self.page = 0;
            view.set_usage_info("".into());
            view.set_usage_at("".into());
            view.set_usage_rows(ModelRc::default());
            view.set_usage_page("".into());
            view.set_usage_count("".into());
            view.set_usage_total("".into());
            view.set_usage_input("".into());
            view.set_usage_output("".into());
            view.set_usage_prev(false);
            view.set_usage_next(false);
            return;
        };
        let range = &snapshot.ranges[range_slot(view.get_range())];
        let contribution = view.get_contribution();
        let mut usage = usage_detail(range, contribution, self.page);
        for row in &mut usage.rows {
            label_account(if contribution { &mut row.login } else { &mut row.name }, &self.names);
        }
        self.page = usage.page;
        view.set_usage_rows(model_of(usage.rows));
        view.set_usage_prev(usage.page > 0);
        view.set_usage_next(usage.page + 1 < usage.pages);
        view.set_usage_page(if usage.pages > 0 {
            format!("{} / {}", usage.page + 1, usage.pages).into()
        } else {
            SharedString::default()
        });
        view.set_usage_count(number(usage.count as u64).into());
        view.set_usage_total(number(usage.totals.total).into());
        view.set_usage_input(number(usage.totals.input).into());
        view.set_usage_output(number(usage.totals.output).into());
        view.set_usage_at(snapshot.at.as_str().into());
        view.set_usage_info(if range.missing > 0 {
            format!(
                "统计自 {} · 未取得用量 {} 次 · 统计可能不完整",
                snapshot.since,
                number(range.missing)
            )
            .into()
        } else if snapshot.incomplete {
            format!("统计自 {} · 统计可能不完整", snapshot.since).into()
        } else {
            SharedString::default()
        });
        if !view.get_usage_failed() && !view.get_usage_busy() {
            view.set_usage_status(if usage.count == 0 {
                "所选范围内暂无用量。".into()
            } else {
                SharedString::default()
            });
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct NodeTotals {
    online: u64,
    available: u64,
    used: u64,
    slots: u64,
}

fn selectable(row: &sharing::NodeRow) -> bool {
    row.online && row.ready && row.active < row.capacity
}

fn node_totals(rows: &[sharing::NodeRow]) -> NodeTotals {
    let mut totals = NodeTotals::default();
    for row in rows.iter().filter(|row| row.online) {
        totals.online += 1;
        totals.available += u64::from(selectable(row));
        totals.used += u64::from(row.active);
        totals.slots += u64::from(row.capacity);
    }
    totals
}

fn sample(value: &str) -> SharedString {
    if value.is_empty() { "—" } else { value }.into()
}

fn node_row(row: &sharing::NodeRow, index: usize) -> SharingNodeRow {
    let metric = &row.metrics[index];
    let reason = if row.reason.is_empty() {
        "—"
    } else {
        row.reason.as_str()
    };
    SharingNodeRow {
        id: row.id.as_str().into(),
        ip: row.ip.as_str().into(),
        login: sample(&row.login),
        state: sample(match row.state.as_str() {
            "就绪" if row.active == 0 => "空闲",
            "就绪" => "正常",
            "已满载" => "满载",
            "冷却中" => "冷却",
            other => other,
        }),
        load: if row.online {
            sample(&row.load)
        } else {
            "—（过期）".into()
        },
        heartbeat: format!("最近心跳 {}", row.heartbeat).into(),
        detail: if row.cooldown > 0 {
            format!("最近失败：{reason} · 冷却剩余 {} 秒", row.cooldown)
        } else {
            format!("最近失败：{reason}")
        }
        .into(),
        success: sample(&metric.success),
        first: sample(&metric.first),
        speed: sample(&metric.speed),
        ratio: if !row.online {
            -1.0
        } else if row.capacity == 0 {
            0.0
        } else {
            // 共享容量限定为 1～64，历史占用超过新上限时进度条封顶。
            let slots = u16::try_from(row.capacity).unwrap_or(u16::MAX);
            let used = u16::try_from(row.active).unwrap_or(slots).min(slots);
            f32::from(used) / f32::from(slots)
        },
        ready: selectable(row),
    }
}

pub(super) fn present_nodes(view: &impl SharingView, rows: &[sharing::NodeRow], summary: &str, names: &AccountNames) {
    view.set_summary(summary.into());
    if rows.is_empty() && summary.is_empty() {
        view.set_online("".into());
        view.set_available("".into());
        view.set_used("".into());
        view.set_slots("".into());
        view.set_nodes(ModelRc::default());
        return;
    }
    let totals = node_totals(rows);
    view.set_online(number(totals.online).into());
    view.set_available(number(totals.available).into());
    view.set_used(number(totals.used).into());
    view.set_slots(number(totals.slots).into());
    let index = range_slot(view.get_node_range());
    view.set_nodes(model_of(
        rows.iter().map(|row| {
            let mut item = node_row(row, index);
            label_account(&mut item.login, names);
            item
        }).collect(),
    ));
}

#[cfg(test)]
mod tests {
    use super::super::{tests::isolated, Model};
    use super::*;

    #[test]
    fn usage_view_shows_incomplete_ranges_tracks_page_bounds_and_preserves_fetch_errors() {
        let (mut state, view) = isolated();
        let mut snapshot = sharing::Snapshot {
            since: "2026-01-01".into(),
            at: "10:30".into(),
            incomplete: true,
            ..sharing::Snapshot::default()
        };
        snapshot.ranges[1].missing = 3;
        snapshot.ranges[1].employees = (0..6)
            .map(|i| sharing::UsageRow {
                id: format!("用户{i}"),
                tokens: sharing::Totals {
                    input: 10,
                    output: 2,
                    total: 12,
                },
                ..Default::default()
            })
            .collect();
        state.usage = Some(snapshot);
        view.set_range(1);
        state.present_usage(&view);
        assert!(*view.usage_next.borrow());
        assert!(!*view.usage_prev.borrow());
        assert_eq!(view.usage_page.borrow().as_str(), "1 / 2");
        assert_eq!(
            view.usage_info.borrow().as_str(),
            "统计自 2026-01-01 · 未取得用量 3 次 · 统计可能不完整"
        );
        assert_eq!(view.usage_input.borrow().as_str(), "60");
        assert_eq!(view.usage_output.borrow().as_str(), "12");
        assert_eq!(view.usage_total.borrow().as_str(), "72");
        assert_eq!(view.usage_at.borrow().as_str(), "10:30");

        state.page = 200;
        state.present_usage(&view);
        assert_eq!(view.usage_page.borrow().as_str(), "2 / 2");
        assert_eq!(view.usage_rows.borrow().row_count(), 1);
        assert!(!*view.usage_next.borrow());
        assert!(*view.usage_prev.borrow());
        view.set_range(8);
        state.present_usage(&view);
        assert_eq!(
            view.usage_info.borrow().as_str(),
            "统计自 2026-01-01 · 统计可能不完整"
        );
        assert_eq!(view.usage_status.borrow().as_str(), "所选范围内暂无用量。");
        assert!(view.usage_page.borrow().is_empty());
        view.set_range(-1);
        view.set_usage_failed(true);
        view.set_usage_status("刷新超时".into());
        state.present_usage(&view);
        assert_eq!(view.usage_status.borrow().as_str(), "刷新超时");
        if let Some(snapshot) = &mut state.usage {
            snapshot.incomplete = false;
        }
        state.present_usage(&view);
        assert!(view.usage_info.borrow().is_empty());
        state.usage = None;
        state.present_usage(&view);
        assert!(view.usage_at.borrow().is_empty());
        assert_eq!(view.usage_rows.borrow().row_count(), 0);
        assert!(view.usage_count.borrow().is_empty());
        assert!(!*view.usage_next.borrow());
    }

    #[test]
    fn nodes_view_maps_load_states_and_clears_previous_totals_when_missing() {
        let (_, view) = isolated();
        let nodes: Vec<_> = [
            ("就绪", 0, 1, "空闲"),
            ("就绪", 1, 2, "正常"),
            ("已满载", 9, 2, "满载"),
            ("冷却中", 0, 0, "冷却"),
        ]
        .into_iter()
        .map(|(state, active, capacity, _)| sharing::NodeRow {
            state: state.into(),
            online: true,
            ready: state == "就绪",
            active,
            capacity,
            cooldown: if state == "冷却中" { 3 } else { 0 },
            ..Default::default()
        })
        .collect();
        view.set_node_range(2);
        present_nodes(&view, &nodes, "中心快照", &AccountNames::new());
        let rows: Vec<_> = view.nodes.borrow().iter().collect();
        assert_eq!(
            rows.iter().map(|r| r.state.to_string()).collect::<Vec<_>>(),
            ["空闲", "正常", "满载", "冷却"]
        );
        assert_eq!(view.available.borrow().as_str(), "2");
        assert_eq!(view.used.borrow().as_str(), "10");
        assert_eq!(view.slots.borrow().as_str(), "5");
        assert!((rows[2].ratio - 1.0).abs() < f32::EPSILON);
        assert!(rows[3].ratio.abs() < f32::EPSILON);
        assert_eq!(rows[3].detail.as_str(), "最近失败：— · 冷却剩余 3 秒");
        present_nodes(&view, &[], "中心快照", &AccountNames::new());
        assert_eq!(view.online.borrow().as_str(), "0");
        present_nodes(&view, &[], "", &AccountNames::new());
        assert!(view.online.borrow().is_empty());
        assert!(view.available.borrow().is_empty());
        assert_eq!(view.nodes.borrow().row_count(), 0);
    }

    #[test]
    fn report_numbers_preserve_magnitude_and_zero_groups() {
        assert_eq!(number(0), "0");
        assert_eq!(number(999), "999");
        assert_eq!(number(1_000_004), "1,000,004");
        assert_eq!(number(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn usage_pages_preserve_ids_and_both_dimensions_keep_full_totals() {
        let row = |id: String, ip: &str, input, output| sharing::UsageRow {
            id,
            ip: ip.into(),
            login: "test007".into(),
            tokens: sharing::Totals {
                input,
                output,
                total: input + output,
            },
        };
        let range = sharing::RangeData {
            employees: (1..=6)
                .map(|i| row(format!("{i:08}"), "", i * 1_000, i * 10))
                .collect(),
            nodes: vec![
                row("deadbeef".into(), "10.0.0.1", 15_000, 150),
                row("deadbeee".into(), "10.0.0.1", 6_000, 60),
            ],
            ..Default::default()
        };
        let first = usage_detail(&range, false, 0);
        assert_eq!(first.rows.len(), 5);
        assert!(first.rows[0].login.is_empty());
        assert_eq!(first.rows[0].name.as_str(), "00000001");
        let second = usage_detail(&range, false, 9);
        assert_eq!((second.page, second.pages, second.count), (1, 2, 6));
        assert_eq!(second.rows.len(), 1);
        assert_eq!(second.rows[0].name.as_str(), "00000006");
        assert_eq!(second.rows[0].total.as_str(), "6,060");
        let nodes = usage_detail(&range, true, 1);
        assert_eq!(nodes.page, 0);
        assert_eq!(nodes.rows[0].id.as_str(), "deadbeef");
        assert_eq!(nodes.rows[0].login.as_str(), "test007");
        assert_eq!(nodes.rows[1].id.as_str(), "deadbeee");
        assert_eq!(nodes.rows[1].name.as_str(), "10.0.0.1");
        assert_eq!(first.totals, second.totals);
        assert_eq!(second.totals, nodes.totals);
        assert_eq!(
            nodes.totals,
            sharing::Totals {
                input: 21_000,
                output: 210,
                total: 21_210
            }
        );
    }

    #[test]
    fn expired_or_full_nodes_are_not_available_and_history_remains_visible() {
        let nodes = [
            sharing::NodeRow {
                online: true,
                ready: true,
                active: 1,
                capacity: 2,
                ..Default::default()
            },
            sharing::NodeRow {
                online: true,
                ready: true,
                active: 2,
                capacity: 2,
                ..Default::default()
            },
            sharing::NodeRow {
                ready: true,
                active: 3,
                capacity: 4,
                load: "3/4".into(),
                login: "test002".into(),
                metrics: [
                    sharing::Metric::default(),
                    sharing::Metric::default(),
                    sharing::Metric {
                        success: "96%".into(),
                        first: "800 ms".into(),
                        ..Default::default()
                    },
                ],
                reason: "心跳已过期".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            node_totals(&nodes),
            NodeTotals {
                online: 2,
                available: 1,
                used: 3,
                slots: 4
            }
        );
        assert!((node_row(&nodes[0], 0).ratio - 0.5).abs() < f32::EPSILON);
        assert!(!node_row(&nodes[1], 0).ready);
        let expired = node_row(&nodes[2], 2);
        assert!(!expired.ready);
        assert_eq!(expired.login.as_str(), "test002");
        assert_eq!(node_row(&nodes[0], 0).login.as_str(), "—");
        assert!(expired.ratio < 0.0);
        assert_eq!(expired.load.as_str(), "—（过期）");
        assert_eq!(expired.success.as_str(), "96%");
        assert_eq!(expired.first.as_str(), "800 ms");
        assert_eq!(expired.speed.as_str(), "—");
        assert_eq!(expired.detail.as_str(), "最近失败：心跳已过期");
        assert_eq!(node_row(&nodes[2], 0).success.as_str(), "—");
    }
}
