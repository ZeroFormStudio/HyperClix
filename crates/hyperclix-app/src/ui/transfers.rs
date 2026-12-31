//! Transfer records shared by the file page and the dashboard.
use super::{
    store::{AppStore, UiCommand},
    util::format_bytes,
};
use crate::{i18n::Language, state::TransferRecord};
use gpui::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::{TransferDirection, TransferEvent, TransferSummary};
use std::sync::Arc;

pub(super) fn direction_label(direction: TransferDirection, lang: Language) -> &'static str {
    lang.text(match direction {
        TransferDirection::Receive => "common.dir.incoming",
        TransferDirection::Send => "common.dir.outgoing",
    })
}

fn details_label(record: &TransferRecord, summary: &TransferSummary, lang: Language) -> String {
    let count = lang.format(
        "dashboard.filesCount",
        &[("count", &summary.files.len().to_string())],
    );
    format!(
        "{} · {} · {} · {count} · {}",
        direction_label(record.direction, lang),
        record.device_name,
        record.timestamp,
        format_bytes(summary.bytes)
    )
}

pub(super) fn history(store: &Entity<AppStore>, cx: &App) -> impl IntoElement {
    let state = store.read(cx);
    let lang = state.lang();
    let theme = cx.theme();
    v_flex()
        .gap_2()
        .flex_shrink_0()
        .child(
            div()
                .text_sm()
                .font_medium()
                .child(lang.text("files.history").to_owned()),
        )
        .children(state.transfer_history.iter().map(|record| {
            let direction = direction_label(record.direction, lang);
            let (icon, title, subtitle) = match &record.event {
                TransferEvent::Complete(summary) => (
                    IconName::CircleCheck,
                    summary
                        .files
                        .first()
                        .map(|file| file.info.name.clone())
                        .unwrap_or_else(|| lang.text("app.transfer.completed").to_owned()),
                    details_label(record, summary, lang),
                ),
                TransferEvent::Failed { message } => (
                    IconName::TriangleAlert,
                    message.clone(),
                    format!(
                        "{direction} · {} · {}",
                        record.device_name, record.timestamp
                    ),
                ),
                TransferEvent::Cancelled => (
                    IconName::X,
                    lang.text("app.transfer.cancelled").to_owned(),
                    format!(
                        "{direction} · {} · {}",
                        record.device_name, record.timestamp
                    ),
                ),
                _ => unreachable!("only terminal transfers enter history"),
            };
            let completed = matches!(record.event, TransferEvent::Complete(_));
            h_flex()
                .id(SharedString::from(format!("tx-history-{}", record.task_id)))
                .p_3()
                .gap_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .items_center()
                .child(Icon::new(icon).size_4().text_color(if completed {
                    theme.primary
                } else {
                    theme.muted_foreground
                }))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().truncate().text_sm().font_medium().child(title))
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(subtitle),
                        ),
                )
                .when(completed, |row| {
                    let store = store.clone();
                    let record = record.clone();
                    row.cursor_pointer()
                        .hover(|s| s.bg(theme.accent))
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size_4()
                                .text_color(theme.muted_foreground),
                        )
                        .on_click(move |_, window, cx| {
                            open_details(store.clone(), record.clone(), window, cx);
                        })
                })
        }))
}

pub(super) fn open_details(
    store: Entity<AppStore>,
    record: Arc<TransferRecord>,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let lang = store.read(cx).lang();
        let theme = cx.theme();
        let TransferEvent::Complete(summary) = &record.event else {
            return dialog;
        };
        dialog
            .centered()
            .w(px(570.))
            .title(lang.text("files.details").to_owned())
            .child(
                div()
                    .text_xs()
                    .mb_2()
                    .text_color(theme.muted_foreground)
                    .child(details_label(&record, summary, lang)),
            )
            .children(summary.files.iter().enumerate().map(|(i, file)| {
                let path = file.path.clone();
                let folder = path.parent().map(ToOwned::to_owned);
                let open_store = store.clone();
                v_flex()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .py_3()
                    .gap_1p5()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_medium().child(file.info.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(path.display().to_string()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format_bytes(file.info.size)),
                            )
                            .when_some(folder, |row, folder| {
                                let store = store.clone();
                                row.child(
                                    Button::new(("tx-folder", i))
                                        .icon(IconName::FolderOpen)
                                        .label(lang.text("notify.openDir").to_owned())
                                        .ghost()
                                        .small()
                                        .on_click(move |_, _, cx| {
                                            store
                                                .read(cx)
                                                .send(UiCommand::OpenTransferPath(folder.clone()));
                                        }),
                                )
                            })
                            .child(
                                Button::new(("tx-open", i))
                                    .label(lang.text("notify.openFile").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        open_store
                                            .read(cx)
                                            .send(UiCommand::OpenTransferPath(path.clone()));
                                    }),
                            ),
                    )
            }))
    });
}
