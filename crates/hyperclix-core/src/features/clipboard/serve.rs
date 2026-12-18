//! UniversalClipboard request serving.
use std::path::Path;

use crate::Result;
use anyhow::Context;
use prost::Message as _;
use tokio::sync::watch;

use super::{BOTH, ContextData, TIMEOUT, mime, release};
use crate::{
    features::files::channel as channel_file,
    protocol::messages::clipboard::{
        ClipboardEnvelope, ClipboardFileContentRequest, ClipboardFileFailure,
        ClipboardFileInfoMeta, ClipboardFileInfoRequest, ClipboardFileInfoResponse,
        ClipboardFileInfoRow, ClipboardHistoryItem, ClipboardHistoryRequest,
        ClipboardHistoryResponse, ClipboardTextRequest, ClipboardTextResponse, ClipboardThumbnail,
        KIND_FILE_CONTENT_REQUEST, KIND_FILE_FAILURE, KIND_FILE_INFO_REQUEST,
        KIND_FILE_INFO_RESPONSE, KIND_HISTORY_REQUEST, KIND_HISTORY_RESPONSE, KIND_TEXT_REQUEST,
        KIND_TEXT_RESPONSE,
    },
    session::{Channel, ChannelEvent},
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
pub(super) async fn serve(
    context: &ContextData,
    channel: Channel,
    mut stopped: watch::Receiver<bool>,
) -> Result<()> {
    let mut incoming = channel.subscribe();
    let result = async {
        loop {
            let event = tokio::select! {
                _ = stopped.changed() => return Ok(()),
                result = incoming.recv() => result?,
            };
            let data = match event {
                ChannelEvent::Closed(_) => return Ok(()),
                ChannelEvent::Data(data) => data,
            };
            if channel_file::decode(&data)?.is_some() {
                continue;
            }
            match ClipboardEnvelope::decode(data.as_slice()) {
                Ok(env) => match env.kind() {
                    KIND_TEXT_REQUEST => {
                        serve_text(context, &channel, env.text_request.unwrap_or_default()).await?;
                    }
                    KIND_FILE_INFO_REQUEST => {
                        serve_file_info(
                            context,
                            &channel,
                            env.file_info_request.unwrap_or_default(),
                        )
                        .await?;
                    }
                    KIND_FILE_CONTENT_REQUEST => {
                        serve_file_content(
                            context,
                            &channel,
                            env.file_content_request.unwrap_or_default(),
                        )
                        .await?;
                    }
                    KIND_HISTORY_REQUEST => {
                        serve_history(context, &channel, env.history_request.unwrap_or_default())
                            .await?;
                    }
                    _ => {}
                },
                Err(error) => {
                    context.session.report_phase(format!(
                        "clipboard: failed to decode phone message: {error:#}"
                    ));
                }
            }
        }
    }
    .await;
    release(context, &channel).await;
    result
}

fn image_thumbnail(path: &Path) -> Result<String> {
    let image = image::open(path)
        .with_context(|| format!("failed to decode clipboard image {}", path.display()))?;
    let thumbnail = image.thumbnail(160, 160);
    let mut bytes = std::io::Cursor::new(Vec::new());
    thumbnail
        .write_to(&mut bytes, image::ImageFormat::Png)
        .context("failed to encode clipboard thumbnail")?;
    Ok(BASE64.encode(bytes.into_inner()))
}

async fn serve_text(
    context: &ContextData,
    channel: &Channel,
    request: ClipboardTextRequest,
) -> Result<()> {
    let sequence = request.sequence() as u8;
    let item = request.item() as usize;
    let code = request.code() as u8;
    let local = context.local.lock().unwrap().get(&sequence).cloned();
    context.session.report_phase(format!(
        "clipboard: phone requested text sequence={sequence} item={item}"
    ));
    let text = local.as_ref().and_then(|value| value.text(item, code));
    let response = ClipboardEnvelope {
        kind: Some(KIND_TEXT_RESPONSE),
        text_response: Some(ClipboardTextResponse {
            sequence: Some(u32::from(sequence)),
            item: Some(item as u64),
            code: Some(u32::from(code)),
            status: text.is_none().then_some(1),
            text: text.map(str::to_owned),
        }),
        ..Default::default()
    };
    channel.send(&response.encode_to_vec()).await?;
    Ok(())
}

async fn serve_file_info(
    context: &ContextData,
    channel: &Channel,
    request: ClipboardFileInfoRequest,
) -> Result<()> {
    let sequence = request.sequence() as u8;
    let local = context.local.lock().unwrap().get(&sequence).cloned();
    context.session.report_phase(format!(
        "clipboard: phone requested file info sequence={sequence}"
    ));
    let mut items = Vec::new();
    if let Some(local) = local.as_ref() {
        for item in 0..local.mimes().len() {
            if let Some(file) = local.file(item)
                && let Ok(metadata) = tokio::fs::metadata(&file.path).await
            {
                items.push(ClipboardFileInfoRow {
                    index: Some(item as u64),
                    info: Some(ClipboardFileInfoMeta {
                        name: Some(
                            file.path
                                .file_name()
                                .context("local clipboard filename is empty")?
                                .to_string_lossy()
                                .into_owned(),
                        ),
                        size: Some(metadata.len()),
                    }),
                });
            }
        }
    }
    let response = ClipboardEnvelope {
        kind: Some(KIND_FILE_INFO_RESPONSE),
        file_info_response: Some(ClipboardFileInfoResponse {
            sequence: Some(u32::from(sequence)),
            status: items.is_empty().then_some(1),
            items,
        }),
        ..Default::default()
    };
    channel.send(&response.encode_to_vec()).await?;
    Ok(())
}

async fn serve_file_content(
    context: &ContextData,
    channel: &Channel,
    request: ClipboardFileContentRequest,
) -> Result<()> {
    let sequence = request.sequence() as u8;
    let item = request.item() as usize;
    let local = context.local.lock().unwrap().get(&sequence).cloned();
    context.session.report_phase(format!(
        "clipboard: phone requested file content sequence={sequence} item={item}"
    ));
    if let Some(file) = local.as_ref().and_then(|value| value.file(item)) {
        let name = file
            .path
            .file_name()
            .context("local clipboard filename is empty")?
            .to_string_lossy()
            .into_owned();
        channel_file::send_file(channel, &file.path, &name, &file.mime_type, "", TIMEOUT).await?;
    } else {
        let response = ClipboardEnvelope {
            kind: Some(KIND_FILE_FAILURE),
            file_failure: Some(ClipboardFileFailure {
                sequence: Some(u32::from(sequence)),
                item: Some(item as u64),
                status: Some(1),
            }),
            ..Default::default()
        };
        channel.send(&response.encode_to_vec()).await?;
    }
    Ok(())
}

async fn serve_history(
    context: &ContextData,
    channel: &Channel,
    request: ClipboardHistoryRequest,
) -> Result<()> {
    let all = context.local.lock().unwrap().clone();
    let mut items = Vec::new();
    for (sequence, local) in &all {
        if local.timestamp < request.timestamp() {
            continue;
        }
        let mut thumbnails = Vec::new();
        for (item, code) in local.mimes().into_iter().enumerate() {
            let mut thumbnail = ClipboardThumbnail {
                code: Some(u32::from(code)),
                ..Default::default()
            };
            if let Some(file) = local.file(item) {
                if let Some(name) = file.path.file_name() {
                    thumbnail.name = Some(name.to_string_lossy().into_owned());
                }
                if let Ok(metadata) = tokio::fs::metadata(&file.path).await {
                    thumbnail.size = Some(metadata.len());
                }
                if file.mime_type.starts_with("image/") {
                    let path = file.path.clone();
                    match tokio::task::spawn_blocking(move || image_thumbnail(&path)).await {
                        Ok(Ok(encoded)) => thumbnail.text = Some(encoded),
                        Ok(Err(error)) => {
                            tracing::warn!(
                                "[clipboard] failed to generate thumbnail sequence={sequence} item={item}: {error:#}"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                "[clipboard] thumbnail task failed sequence={sequence} item={item}: {error:#}"
                            );
                        }
                    }
                }
            } else if let Some(text) = local.content.html.as_ref().or(local.content.text.as_ref()) {
                thumbnail.size = Some(text.len() as u64);
                let end = text
                    .char_indices()
                    .take_while(|(index, ch)| index + ch.len_utf8() <= 2048)
                    .last()
                    .map(|(index, ch)| index + ch.len_utf8())
                    .unwrap_or(0);
                thumbnail.text = Some(text[..end].to_owned());
                let complete = end == text.len() && code != mime::code(BOTH);
                thumbnail.complete = complete.then_some(true);
            }
            thumbnails.push(thumbnail);
        }
        items.push(ClipboardHistoryItem {
            sequence: Some(u32::from(*sequence)),
            timestamp: Some(local.timestamp),
            thumbnails,
        });
    }
    let last_sequence = all
        .iter()
        .max_by_key(|(_, value)| value.timestamp)
        .map(|(sequence, _)| u32::from(*sequence));
    let response = ClipboardEnvelope {
        kind: Some(KIND_HISTORY_RESPONSE),
        history_response: Some(ClipboardHistoryResponse {
            last_sequence,
            status: items.is_empty().then_some(1),
            items,
        }),
        ..Default::default()
    };
    channel.send(&response.encode_to_vec()).await?;
    Ok(())
}
