//! UniversalClipboard content pulling.
use std::{collections::BTreeMap, sync::atomic::Ordering};

use crate::Result;
use anyhow::{Context, bail, ensure};
use prost::Message as _;
use tokio::sync::{broadcast, watch};

use super::{
    BOTH, ClipboardContent, ClipboardFile, ContextData, HTML, TEXT, TIMEOUT, TopicAdvertisement,
    channel_file, mime, release, with_channel,
};
use crate::{
    protocol::messages::clipboard::{
        ClipboardEnvelope, ClipboardFileContentRequest, ClipboardFileInfoRequest,
        ClipboardTextRequest, KIND_FILE_CONTENT_REQUEST, KIND_FILE_FAILURE, KIND_FILE_INFO_REQUEST,
        KIND_FILE_INFO_RESPONSE, KIND_TEXT_REQUEST, KIND_TEXT_RESPONSE,
    },
    session::{Channel, ChannelEvent},
};
pub(super) fn inline_content(metadata: &TopicAdvertisement) -> Option<ClipboardContent> {
    // Single TEXT/HTML advertisements carry the complete UTF-8 value inline
    // when shorter than the 2048-byte preview limit.
    if metadata.advanced
        || metadata.mimes.len() != 1
        || metadata.extended.is_empty()
        || metadata.extended.len() >= 2048
    {
        return None;
    }
    let value = String::from_utf8(metadata.extended.clone()).ok()?;
    match mime::name(metadata.mimes[0]) {
        TEXT => Some(ClipboardContent {
            text: Some(value),
            ..Default::default()
        }),
        HTML => Some(ClipboardContent {
            html: Some(value),
            ..Default::default()
        }),
        _ => None,
    }
}
async fn receive_message(
    incoming: &mut broadcast::Receiver<ChannelEvent>,
    expected: u64,
) -> Result<ClipboardEnvelope> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match incoming.recv().await {
                Ok(ChannelEvent::Closed(reason)) => {
                    bail!("clipboard content channel closed: {reason}")
                }
                Ok(ChannelEvent::Data(data)) => {
                    if channel_file::decode(&data)?.is_some() {
                        continue;
                    }
                    let message = ClipboardEnvelope::decode(data.as_slice())?;
                    if message.kind() == expected {
                        return Ok(message);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        "[clipboard] content channel lagged by {skipped} events; continuing"
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    bail!("clipboard content channel ended");
                }
            }
        }
    })
    .await
    .context("timed out waiting for phone clipboard content response")?
}
async fn request_text(
    channel: &Channel,
    incoming: &mut broadcast::Receiver<ChannelEvent>,
    sequence: u8,
    item: usize,
    code: u8,
) -> Result<Option<String>> {
    let req = ClipboardEnvelope {
        kind: Some(KIND_TEXT_REQUEST),
        text_request: Some(ClipboardTextRequest {
            sequence: Some(u32::from(sequence)),
            item: Some(item as u64),
            code: Some(u32::from(code)),
        }),
        ..Default::default()
    };
    channel.send(&req.encode_to_vec()).await?;
    let reply = receive_message(incoming, KIND_TEXT_RESPONSE)
        .await
        .with_context(|| {
            format!(
                "UniversalClipboard full text request sequence={sequence} item={item} mime={code}"
            )
        })?
        .text_response
        .unwrap_or_default();
    ensure!(
        reply.sequence() as u8 == sequence && reply.item() as usize == item,
        "phone clipboard text response does not match request"
    );
    match reply.status() {
        0 => Ok(Some(reply.text.unwrap_or_default())),
        1 => Ok(None),
        value => bail!("phone rejected clipboard text request: status={value}"),
    }
}
pub(super) async fn fetch(
    context: &ContextData,
    metadata: &TopicAdvertisement,
    mut stopped: watch::Receiver<bool>,
    generation: u64,
    mut updates: watch::Receiver<()>,
) -> Result<Option<ClipboardContent>> {
    if context.generation.load(Ordering::Acquire) != generation {
        return Ok(None);
    }
    context.session.report_phase(format!(
        "clipboard: fetching sequence={} items={}",
        metadata.sequence,
        metadata.mimes.len()
    ));
    let Some(channel) = with_channel(context, &mut stopped, &mut updates).await? else {
        return Ok(None);
    };
    context.session.report_phase(format!(
        "clipboard: content channel established sequence={} channel={}",
        metadata.sequence,
        channel.id()
    ));
    let mut incoming = channel.subscribe();
    if context.generation.load(Ordering::Acquire) != generation {
        release(context, &channel).await;
        return Ok(None);
    }
    let mut job = context.clone();
    job.cache = context.cache.join(uuid::Uuid::new_v4().to_string());
    let result = async {
        tokio::fs::create_dir(&job.cache).await?;
        tokio::select! {
            _ = stopped.changed() => Ok(None),
            _ = updates.changed() => Ok(None),
            result = fetch_contents(&job, &channel, &mut incoming, metadata) => result.map(Some),
        }
    }
    .await;
    release(context, &channel).await;
    if matches!(&result, Ok(None)) {
        context.session.report_phase(format!(
            "clipboard: cancelled stale fetch sequence={}",
            metadata.sequence
        ));
    }
    if !matches!(&result, Ok(Some(content)) if !content.files.is_empty()) {
        let _ = tokio::fs::remove_dir_all(&job.cache).await;
    }
    result
}
async fn fetch_contents(
    context: &ContextData,
    channel: &Channel,
    incoming: &mut broadcast::Receiver<ChannelEvent>,
    metadata: &TopicAdvertisement,
) -> Result<ClipboardContent> {
    let (mut content, files) = fetch_text_contents(channel, incoming, metadata).await?;
    content.files = fetch_files(context, channel, incoming, metadata, files).await?;
    context.session.report_phase(format!(
        "clipboard: fetched full content sequence={} text={} html={} files={}",
        metadata.sequence,
        content.text.is_some(),
        content.html.is_some(),
        content.files.len()
    ));
    Ok(content)
}

async fn fetch_text_contents(
    channel: &Channel,
    incoming: &mut broadcast::Receiver<ChannelEvent>,
    metadata: &TopicAdvertisement,
) -> Result<(ClipboardContent, Vec<(usize, String)>)> {
    let mut content = ClipboardContent::default();
    let mut files = Vec::new();
    for (index, code) in metadata.mimes.iter().copied().enumerate() {
        match mime::name(code) {
            TEXT => {
                content.text = request_text(
                    channel,
                    incoming,
                    metadata.sequence,
                    index,
                    mime::code(TEXT),
                )
                .await?
            }
            HTML => {
                content.html = request_text(
                    channel,
                    incoming,
                    metadata.sequence,
                    index,
                    mime::code(HTML),
                )
                .await?
            }
            BOTH => {
                content.text = request_text(
                    channel,
                    incoming,
                    metadata.sequence,
                    index,
                    mime::code(TEXT),
                )
                .await?;
                content.html = request_text(
                    channel,
                    incoming,
                    metadata.sequence,
                    index,
                    mime::code(HTML),
                )
                .await?;
            }
            name => files.push((index, name.to_owned())),
        }
    }
    Ok((content, files))
}

async fn fetch_files(
    context: &ContextData,
    channel: &Channel,
    incoming: &mut broadcast::Receiver<ChannelEvent>,
    metadata: &TopicAdvertisement,
    files: Vec<(usize, String)>,
) -> Result<Vec<ClipboardFile>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let info_req = ClipboardEnvelope {
        kind: Some(KIND_FILE_INFO_REQUEST),
        file_info_request: Some(ClipboardFileInfoRequest {
            sequence: Some(u32::from(metadata.sequence)),
        }),
        ..Default::default()
    };
    channel.send(&info_req.encode_to_vec()).await?;
    let info = receive_message(incoming, KIND_FILE_INFO_RESPONSE)
        .await
        .context("UniversalClipboard file info request")?
        .file_info_response
        .unwrap_or_default();
    ensure!(
        info.sequence() as u8 == metadata.sequence,
        "phone clipboard file info sequence mismatch"
    );
    ensure!(
        info.status() == 0,
        "phone clipboard file no longer exists: status={}",
        info.status()
    );
    let info: BTreeMap<usize, (String, u64)> = info
        .items
        .into_iter()
        .map(|row| {
            let idx = row.index() as usize;
            let meta = row.info.unwrap_or_default();
            (idx, (meta.name.unwrap_or_default(), meta.size.unwrap_or(0)))
        })
        .collect();
    let mut out = Vec::new();
    for (item, mime_type) in files {
        let (name, size) = info
            .get(&item)
            .context("phone clipboard missing file metadata for item")?;
        let basename = crate::common::safe_filename(name, "file");
        let directory = context.cache.join(uuid::Uuid::new_v4().to_string());
        tokio::fs::create_dir(&directory).await?;
        let destination = directory.join(basename);
        let content_req = ClipboardEnvelope {
            kind: Some(KIND_FILE_CONTENT_REQUEST),
            file_content_request: Some(ClipboardFileContentRequest {
                sequence: Some(u32::from(metadata.sequence)),
                item: Some(item as u64),
            }),
            ..Default::default()
        };
        channel.send(&content_req.encode_to_vec()).await?;
        let received =
            channel_file::receive_file(channel, incoming, &destination, TIMEOUT, |data| {
                let message = ClipboardEnvelope::decode(data)?;
                if message.kind() == KIND_FILE_FAILURE {
                    let failure = message.file_failure.unwrap_or_default();
                    bail!(
                        "phone rejected clipboard file content request: status={}",
                        failure.status()
                    );
                }
                Ok(())
            })
            .await
            .with_context(|| {
                format!(
                    "UniversalClipboard file receive sequence={} item={item}",
                    metadata.sequence
                )
            })?;
        ensure!(
            received.bytes == *size,
            "clipboard file size does not match phone metadata"
        );
        out.push(ClipboardFile {
            path: received.path,
            mime_type,
        });
    }
    Ok(out)
}
