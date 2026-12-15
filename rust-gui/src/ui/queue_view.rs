//! Persistent VOD Queue view: summary counters, expandable rows, progress bars, cancel/retry/remove.

use crate::{theme::*, ui::MainView};
use gpui_kit::{
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    prelude::FluentBuilder as _,
    *,
};
use stream_archive_server::model::QueueMoveDirection;

pub fn render_queue_page(view: &MainView, cx: &mut Context<MainView>) -> Div {
    let state = view.controller.read(cx).state.clone();
    let mut page = div().flex().flex_col().gap(px(12.0)).w_full();
    let has_clearable = state
        .queue_rows
        .iter()
        .any(|row| matches!(row.state.as_str(), "COMPLETED" | "CANCELLED"));
    let has_retryable_failed = state
        .queue_rows
        .iter()
        .any(|row| matches!(row.state.as_str(), "FAILED" | "INTERRUPTED"));

    page = page.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(section_header(
                "VOD 대기열 (Queue)",
                "SQLite에 영구 보관되는 VOD 다운로드 대기열입니다. 대기 순서 변경·일시정지·일시적 네트워크 오류 자동 재시도를 지원합니다.",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .when(state.queue_paused, |el| {
                        el.child(status_pill("일시정지됨", "warn", false))
                    })
                    .child(metric_chip("진행", &state.queue_active_count, ACCENT))
                    .child(metric_chip("대기", &state.queue_queued_count, TEXT_PRIMARY))
                    .child(metric_chip("완료", &state.queue_completed_count, OK_FG))
                    .child(metric_chip("실패", &state.queue_failed_count, ERR_FG))
                    .child(if state.queue_paused {
                        Button::new("queue-pause-btn")
                            .primary()
                            .small()
                            .disabled(state.queue_busy)
                            .label("대기열 재개")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |c, _| c.queue_toggle_pause());
                                cx.notify();
                            }))
                    } else {
                        Button::new("queue-pause-btn")
                            .outline()
                            .small()
                            .disabled(state.queue_busy)
                            .label("일시정지")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |c, _| c.queue_toggle_pause());
                                cx.notify();
                            }))
                    })
                    .child(
                        Button::new("queue-retry-failed-btn")
                            .outline()
                            .small()
                            .disabled(state.queue_busy || !has_retryable_failed)
                            .label("실패 일괄 재시도")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |c, _| c.queue_retry_failed());
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("queue-clear-completed-btn")
                            .outline()
                            .small()
                            .disabled(state.queue_busy || !has_clearable)
                            .label("완료 항목 정리")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |c, _| c.queue_clear_completed());
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("queue-refresh-btn")
                            .outline()
                            .small()
                            .disabled(state.queue_busy)
                            .label("새로고침")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |c, _| c.queue_refresh());
                                cx.notify();
                            })),
                    ),
            ),
    );

    if !state.queue_message.is_empty() {
        page = page.child(notice_banner(&state.queue_message));
    }
    if state.queue_paused {
        page = page.child(notice_banner(
            "대기열이 일시정지 상태입니다. 현재 진행 중인 다운로드만 완료되며, '대기열 재개'를 누르면 다음 항목을 이어서 시작합니다.",
        ));
    }

    if state.queue_rows.is_empty() {
        page =
            page.child(
                surface_card()
                    .p(px(28.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(if state.queue_loaded {
                                "대기열에 등록된 작업이 없습니다."
                            } else {
                                "대기열을 불러오는 중..."
                            }),
                    )
                    .child(div().text_size(px(11.5)).text_color(rgb(TEXT_MUTED)).child(
                        "VOD 분석 탭에서 영상을 분석한 뒤 '대기열 추가'를 눌러 등록하세요.",
                    )),
            );
        return page;
    }

    let mut list = surface_card().overflow_hidden().flex().flex_col();
    for (idx, row) in state.queue_rows.iter().enumerate() {
        let expanded = state.expanded_queue_id == row.id;
        let toggle_id = row.id.clone();
        let top_id = row.id.clone();
        let up_id = row.id.clone();
        let down_id = row.id.clone();
        let cancel_id = row.id.clone();
        let retry_id = row.id.clone();
        let remove_id = row.id.clone();
        let play_path = (row.state == "COMPLETED" && !row.output_file.is_empty())
            .then(|| row.output_file.clone());
        let folder_path = if !row.output_file.is_empty() {
            row.output_file.clone()
        } else {
            row.output_directory.clone()
        };

        let mut actions = div().flex().items_center().gap(px(5.0)).flex_shrink_0();
        if row.can_move_up || row.can_move_down {
            actions = actions
                .child(
                    Button::new(("q-top", idx))
                        .ghost()
                        .xsmall()
                        .disabled(state.queue_busy || !row.can_move_up)
                        .label("맨 위")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = top_id.clone();
                            this.controller
                                .update(cx, |c, _| c.queue_reorder(id, QueueMoveDirection::Top));
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("q-up", idx))
                        .outline()
                        .xsmall()
                        .disabled(state.queue_busy || !row.can_move_up)
                        .label("▲")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = up_id.clone();
                            this.controller
                                .update(cx, |c, _| c.queue_reorder(id, QueueMoveDirection::Up));
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("q-down", idx))
                        .outline()
                        .xsmall()
                        .disabled(state.queue_busy || !row.can_move_down)
                        .label("▼")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = down_id.clone();
                            this.controller
                                .update(cx, |c, _| c.queue_reorder(id, QueueMoveDirection::Down));
                            cx.notify();
                        })),
                );
        }
        if let Some(play_path) = play_path {
            actions = actions.child(
                Button::new(("q-play", idx))
                    .primary()
                    .xsmall()
                    .label("영상 재생")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let p = play_path.clone();
                        this.controller.update(cx, |c, _| c.open_media_file(p));
                    })),
            );
        }
        if !folder_path.is_empty() {
            actions = actions.child(
                Button::new(("q-folder", idx))
                    .ghost()
                    .xsmall()
                    .label("폴더")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let p = folder_path.clone();
                        this.controller.update(cx, |c, _| c.live_open_folder(p));
                    })),
            );
        }
        if row.can_cancel {
            actions = actions.child(
                Button::new(("q-cancel", idx))
                    .danger()
                    .xsmall()
                    .disabled(state.queue_busy)
                    .label("취소")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = cancel_id.clone();
                        this.controller
                            .update(cx, |c, _| c.queue_action(id, "cancel".into()));
                        cx.notify();
                    })),
            );
        }
        if row.can_retry {
            actions = actions.child(
                Button::new(("q-retry", idx))
                    .primary()
                    .xsmall()
                    .disabled(state.queue_busy)
                    .label(if row.waiting_auto_retry {
                        "즉시 재시도"
                    } else {
                        "재시도"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = retry_id.clone();
                        this.controller
                            .update(cx, |c, _| c.queue_action(id, "retry".into()));
                        cx.notify();
                    })),
            );
        }
        if row.can_remove {
            actions = actions.child(
                Button::new(("q-remove", idx))
                    .outline()
                    .xsmall()
                    .disabled(state.queue_busy)
                    .label("삭제")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = remove_id.clone();
                        this.controller
                            .update(cx, |c, _| c.queue_action(id, "remove".into()));
                        cx.notify();
                    })),
            );
        }
        actions = actions.child(
            Button::new(("q-expand", idx))
                .ghost()
                .xsmall()
                .label(if expanded { "접기" } else { "상세" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = toggle_id.clone();
                    this.controller
                        .update(cx, |c, _| c.queue_toggle_expand(&id));
                    cx.notify();
                })),
        );

        let mut item_el = div()
            .px(px(12.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(0x1f252e))
            .hover(|s| s.bg(rgb(0x1b212a)))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .flex_1()
                            .min_w_0()
                            .when_some(row.queue_position, |el, pos| {
                                el.child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(BG_CHROME))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child(format!("#{pos}")),
                                )
                            })
                            .child(platform_badge(&row.platform))
                            .child(status_pill(
                                &row.state_label,
                                &row.state_tone,
                                row.state == "RUNNING",
                            ))
                            .when(!row.auto_retry_label.is_empty(), |el| {
                                el.child(status_pill(&row.auto_retry_label, "warn", false))
                            })
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .truncate()
                                    .child(row.title.clone()),
                            ),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .child(progress_bar(row.percent, &row.state_tone)),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(format!("{} · {}", row.percent_label, row.part_progress)),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("시도 {}회", row.attempts)),
                    ),
            );

        if !row.message.is_empty() {
            item_el = item_el.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT_MUTED))
                    .child(row.message.clone()),
            );
        }

        if expanded {
            item_el = item_el.child(
                div()
                    .mt(px(4.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(rgb(BG_CHROME))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!("작업 ID: {} · 스트리머: {}", row.id, row.streamer))
                    .child(format!("URL: {}", row.url))
                    .child(format!("저장 폴더: {}", row.output_directory))
                    .when(!row.output_file.is_empty(), |el| {
                        el.child(format!("출력 파일: {}", row.output_file))
                    })
                    .child(format!(
                        "등록: {} · 시작: {} · 완료: {}",
                        row.created_at, row.started_at, row.finished_at
                    )),
            );
        }

        list = list.child(item_el);
    }

    page.child(list)
}
