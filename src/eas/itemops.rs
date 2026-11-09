//! ItemOperations and GetAttachment.

use anyhow::{anyhow, Result};
use base64::Engine;

use super::convert::{email, Options};
use super::folders::resolve;
use super::sync::{convert_raw, parse_server_id};
use super::{Ctx, Reply};
use crate::backend::Kind;
use crate::wbxml::{self, Element};

/// Load one attachment by FileReference. Returns (name, content type, bytes).
async fn load_attachment(ctx: &mut Ctx, fref: &str) -> Result<(String, String, Vec<u8>)> {
    let (col, uid, idx) =
        email::parse_file_reference(fref).ok_or_else(|| anyhow!("invalid file reference"))?;
    let folder = resolve(ctx, &col)
        .await?
        .ok_or_else(|| anyhow!("not found"))?;
    if folder.kind() != Kind::Mail {
        return Err(anyhow!("not found"));
    }
    let m = ctx.sess.fetch_mail(folder.path(), uid).await?;
    email::attachment(&m.body, idx).ok_or_else(|| anyhow!("not found"))
}

fn attachments_allowed(ctx: &Ctx) -> bool {
    !ctx.s.provisioning.enabled || ctx.s.policy_for(ctx.user()).attenabled
}

fn max_att(ctx: &Ctx) -> usize {
    let bytes = ctx.s.sync.max_attachment_mb.saturating_mul(1024 * 1024);
    let mut m = bytes.min(usize::MAX as u64) as usize;
    if ctx.s.provisioning.enabled {
        let p = ctx.s.policy_for(ctx.user()).maxattsize;
        if p >= 0 {
            m = m.min((p as u64).min(usize::MAX as u64) as usize);
        }
    }
    m
}

pub async fn get_attachment(ctx: &mut Ctx) -> Result<Reply> {
    let name = ctx.req.attachment_name.clone().unwrap_or_default();
    if !attachments_allowed(ctx) {
        return Ok(Reply::Status(axum::http::StatusCode::FORBIDDEN));
    }
    match load_attachment(ctx, &name).await {
        Ok((_, _, data)) if data.len() > max_att(ctx) => {
            Ok(Reply::Status(axum::http::StatusCode::PAYLOAD_TOO_LARGE))
        }
        Ok((_, _ct, data)) => {
            ctx.items_out += 1;
            Ok(Reply::Raw("application/octet-stream", data))
        }
        Err(e) => {
            ctx.status = format!("attachment: {e}");
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("invalid file reference") || msg.contains("not found") {
                Ok(Reply::Status(axum::http::StatusCode::NOT_FOUND))
            } else {
                Err(e)
            }
        }
    }
}

fn parse_range(r: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let (a, b) = r.split_once('-')?;
    let a: usize = a.trim().parse().ok()?;
    let b: usize = b.trim().parse().ok()?;
    if a > b || a >= total {
        return None;
    }
    Some((a, b.min(total - 1)))
}

pub async fn item_operations(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let Some(req) = req else {
        return Ok(Reply::Wbxml(
            Element::new("ItemOperations:ItemOperations").with_text("ItemOperations:Status", "2"),
        ));
    };
    let multipart = ctx.req.accept_multipart;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut response = Element::new("ItemOperations:Response");
    for op in &req.children {
        match op.tag() {
            "Fetch" => {
                let mut f = Element::new("ItemOperations:Fetch");
                let opts = op
                    .child("ItemOperations:Options")
                    .map(Options::parse)
                    .unwrap_or_default();
                let range = op
                    .child("ItemOperations:Options")
                    .and_then(|o| o.child_text("ItemOperations:Range"));
                if let Some(fref) = op.child_text("AirSyncBase:FileReference") {
                    if !attachments_allowed(ctx) {
                        f.push_text("ItemOperations:Status", "16");
                        f.push_text("AirSyncBase:FileReference", fref);
                        response.push(f);
                        continue;
                    }
                    match load_attachment(ctx, &fref).await {
                        Ok((_, ct, data)) if data.len() > max_att(ctx) => {
                            let _ = ct;
                            f.push_text("ItemOperations:Status", "11");
                            f.push_text("AirSyncBase:FileReference", fref);
                        }
                        Ok((_, ct, data)) => {
                            let total = data.len();
                            let (slice, rng) =
                                match range.as_deref().and_then(|r| parse_range(r, total)) {
                                    Some((a, b)) => (
                                        &data[a..=b.min(total.saturating_sub(1))],
                                        Some(format!("{a}-{b}")),
                                    ),
                                    None if range.is_some() => {
                                        f.push_text("ItemOperations:Status", "8");
                                        f.push_text("AirSyncBase:FileReference", fref);
                                        response.push(f);
                                        continue;
                                    }
                                    None => (&data[..], None),
                                };
                            f.push_text("ItemOperations:Status", "1");
                            f.push_text("AirSyncBase:FileReference", fref);
                            let mut props = Element::new("ItemOperations:Properties");
                            props.push_text("AirSyncBase:ContentType", ct);
                            if let Some(r) = rng {
                                props.push_text("ItemOperations:Range", r);
                                props.push_text("ItemOperations:Total", total.to_string());
                            }
                            if multipart {
                                parts.push(slice.to_vec());
                                props.push_text("ItemOperations:Part", parts.len().to_string());
                            } else {
                                props.push_text(
                                    "ItemOperations:Data",
                                    base64::engine::general_purpose::STANDARD.encode(slice),
                                );
                            }
                            f.push(props);
                            ctx.items_out += 1;
                        }
                        Err(e) => {
                            tracing::info!(user = %ctx.user(), "attachment fetch failed: {e:#}");
                            let msg = e.to_string().to_ascii_lowercase();
                            let status = if msg.contains("invalid file reference") {
                                "15"
                            } else if msg.contains("not found") {
                                "6"
                            } else {
                                "3"
                            };
                            f.push_text("ItemOperations:Status", status);
                            f.push_text("AirSyncBase:FileReference", fref);
                        }
                    }
                    response.push(f);
                    continue;
                }
                // item fetch (by CollectionId + ServerId, or LongId from Search)
                let (col, sid) = match (
                    op.child_text("AirSync:CollectionId"),
                    op.child_text("AirSync:ServerId"),
                    op.child_text("Search:LongId"),
                ) {
                    (Some(c), Some(s), _) => (c, s),
                    (_, _, Some(l)) => (super::sync::collection_of(&l).to_string(), l),
                    _ => {
                        f.push_text("ItemOperations:Status", "2");
                        response.push(f);
                        continue;
                    }
                };
                let res: Result<Element> = async {
                    let folder = resolve(ctx, &col)
                        .await?
                        .ok_or_else(|| anyhow!("not found"))?;
                    let id = parse_server_id(ctx, &sid, &folder.id)
                        .await?
                        .ok_or_else(|| anyhow!("not found"))?;
                    let raw = ctx
                        .sess
                        .fetch(&folder, std::slice::from_ref(&id))
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow!("not found"))?;
                    let app = convert_raw(ctx, &col, folder.kind(), &raw, &opts)
                        .ok_or_else(|| anyhow!("conversion failed"))?;
                    Ok(app)
                }
                .await;
                match res {
                    Ok(app) => {
                        f.push_text("ItemOperations:Status", "1");
                        if op.has("Search:LongId") {
                            f.push_text("Search:LongId", sid.clone());
                        } else {
                            f.push_text("AirSync:CollectionId", col.clone());
                            f.push_text("AirSync:ServerId", sid.clone());
                        }
                        let mut props = Element::new("ItemOperations:Properties");
                        props.children = app.children;
                        f.push(props);
                        ctx.items_out += 1;
                    }
                    Err(e) => {
                        f.push_text(
                            "ItemOperations:Status",
                            if e.to_string().contains("not found") {
                                "6"
                            } else {
                                "3"
                            },
                        );
                        f.push_text("AirSync:CollectionId", col);
                        f.push_text("AirSync:ServerId", sid);
                    }
                }
                response.push(f);
            }
            "EmptyFolderContents" => {
                let col = op.child_text("AirSync:CollectionId").unwrap_or_default();
                let mut e = Element::new("ItemOperations:EmptyFolderContents");
                let res: Result<()> = async {
                    let folder = resolve(ctx, &col)
                        .await?
                        .ok_or_else(|| anyhow!("not found"))?;
                    match folder.kind() {
                        Kind::Mail => ctx.sess.mail_empty(&folder).await,
                        _ => {
                            let l = ctx.sess.list(&folder, None).await?;
                            for (id, _) in l.items {
                                ctx.sess.dav_delete(&folder, &id).await?;
                            }
                            Ok(())
                        }
                    }
                }
                .await;
                e.push_text("ItemOperations:Status", if res.is_ok() { "1" } else { "3" });
                e.push_text("AirSync:CollectionId", col);
                response.push(e);
            }
            "Move" => {
                let mut m = Element::new("ItemOperations:Move");
                m.push_text("ItemOperations:Status", "2");
                if let Some(c) = op.child("ItemOperations:ConversationId") {
                    m.push(c.clone());
                }
                response.push(m);
            }
            _ => {}
        }
    }
    let root = Element::new("ItemOperations:ItemOperations")
        .with_text("ItemOperations:Status", "1")
        .with(response);
    if multipart {
        let wb = wbxml::encode(&root);
        let mut all = vec![wb];
        all.extend(parts);
        let n = all.len();
        let n_i32 = i32::try_from(n).map_err(|_| anyhow!("too many multipart parts"))?;
        let header_len = n
            .checked_mul(8)
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| anyhow!("multipart response too large"))?;
        let total_len = all.iter().try_fold(header_len, |acc, p| {
            acc.checked_add(p.len())
                .ok_or_else(|| anyhow!("multipart response too large"))
        })?;
        if total_len > i32::MAX as usize {
            return Err(anyhow!("multipart response too large"));
        }
        let mut body = Vec::with_capacity(total_len);
        body.extend_from_slice(&n_i32.to_le_bytes());
        let mut offset = header_len;
        for p in &all {
            let off = i32::try_from(offset).map_err(|_| anyhow!("multipart response too large"))?;
            let len = i32::try_from(p.len()).map_err(|_| anyhow!("multipart part too large"))?;
            body.extend_from_slice(&off.to_le_bytes());
            body.extend_from_slice(&len.to_le_bytes());
            offset = offset
                .checked_add(p.len())
                .ok_or_else(|| anyhow!("multipart response too large"))?;
        }
        for p in all {
            body.extend_from_slice(&p);
        }
        return Ok(Reply::Raw("application/vnd.ms-sync.multipart", body));
    }
    Ok(Reply::Wbxml(root))
}
