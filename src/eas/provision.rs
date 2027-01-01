//! Provision command (policies + remote wipe).

use anyhow::Result;
use rand::Rng;

use super::{Ctx, Reply};
use crate::config::Policy;
use crate::db::{self, DeviceField, DeviceInfo};
use crate::util::sha256_hex;
use crate::wbxml::Element;

pub fn policy_hash(p: &Policy) -> String {
    sha256_hex(serde_json::to_string(p).unwrap_or_default().as_bytes())[..16].to_string()
}

pub fn policy_hash_matches(ctx: &Ctx) -> bool {
    let p = ctx.s.policy_for(ctx.user());
    ctx.dev.policy_hash.is_empty() || ctx.dev.policy_hash == policy_hash(p)
}

fn b(v: bool) -> &'static str {
    if v {
        "1"
    } else {
        "0"
    }
}

/// MS-ASPROV EASProvisionDoc.
pub fn provision_doc(p: &Policy, ver: u32) -> Element {
    let mut d = Element::new("Provision:EASProvisionDoc");
    d.push_text("Provision:DevicePasswordEnabled", b(p.devpwenabled));
    d.push_text(
        "Provision:AlphanumericDevicePasswordRequired",
        b(p.alphanumpwreq),
    );
    d.push_text("Provision:PasswordRecoveryEnabled", b(p.pwrecoveryenabled));
    d.push_text("Provision:DeviceEncryptionEnabled", b(p.devencenabled));
    d.push_text("Provision:AttachmentsEnabled", b(p.attenabled));
    d.push_text(
        "Provision:MinDevicePasswordLength",
        p.mindevpwlenngth.to_string(),
    );
    d.push_text(
        "Provision:MaxInactivityTimeDeviceLock",
        p.maxinacttimedevlock.to_string(),
    );
    d.push_text(
        "Provision:MaxDevicePasswordFailedAttempts",
        p.maxdevpwfailedattempts.to_string(),
    );
    if p.maxattsize >= 0 {
        d.push_text("Provision:MaxAttachmentSize", p.maxattsize.to_string());
    } else {
        d.push(Element::new("Provision:MaxAttachmentSize"));
    }
    d.push_text("Provision:AllowSimpleDevicePassword", b(p.allowsimpledevpw));
    if p.devpwexpiration > 0 {
        d.push_text(
            "Provision:DevicePasswordExpiration",
            p.devpwexpiration.to_string(),
        );
    } else {
        d.push(Element::new("Provision:DevicePasswordExpiration"));
    }
    d.push_text(
        "Provision:DevicePasswordHistory",
        p.devpwhistory.to_string(),
    );
    if ver >= 121 {
        d.push_text("Provision:AllowStorageCard", b(p.allowstoragecard));
        d.push_text("Provision:AllowCamera", b(p.allowcam));
        d.push_text("Provision:RequireDeviceEncryption", b(p.reqdevenc));
        d.push_text(
            "Provision:AllowUnsignedApplications",
            b(p.allowunsignedapps),
        );
        d.push_text(
            "Provision:AllowUnsignedInstallationPackages",
            b(p.allowunsignedinstallationpackages),
        );
        d.push_text(
            "Provision:MinDevicePasswordComplexCharacters",
            p.mindevcomplexchars.to_string(),
        );
        d.push_text("Provision:AllowWiFi", b(p.allowwifi));
        d.push_text("Provision:AllowTextMessaging", b(p.allowtextmessaging));
        d.push_text("Provision:AllowPOPIMAPEmail", b(p.allowpopimapemail));
        d.push_text("Provision:AllowBluetooth", p.allowbluetooth.to_string());
        d.push_text("Provision:AllowIrDA", b(p.allowirda));
        d.push_text(
            "Provision:RequireManualSyncWhenRoaming",
            b(p.reqmansyncroam),
        );
        d.push_text("Provision:AllowDesktopSync", b(p.allowdesktopsync));
        d.push_text(
            "Provision:MaxCalendarAgeFilter",
            p.maxcalagefilter.to_string(),
        );
        d.push_text("Provision:AllowHTMLEmail", b(p.allowhtmlemail));
        d.push_text(
            "Provision:MaxEmailAgeFilter",
            p.maxemailagefilter.to_string(),
        );
        if p.maxemailbodytruncsize >= 0 {
            d.push_text(
                "Provision:MaxEmailBodyTruncationSize",
                p.maxemailbodytruncsize.to_string(),
            );
        } else {
            d.push(Element::new("Provision:MaxEmailBodyTruncationSize"));
        }
        if p.maxemailhtmlbodytruncsize >= 0 {
            d.push_text(
                "Provision:MaxEmailHTMLBodyTruncationSize",
                p.maxemailhtmlbodytruncsize.to_string(),
            );
        } else {
            d.push(Element::new("Provision:MaxEmailHTMLBodyTruncationSize"));
        }
        d.push_text(
            "Provision:RequireSignedSMIMEMessages",
            b(p.reqsignedsmimemessages),
        );
        d.push_text(
            "Provision:RequireEncryptedSMIMEMessages",
            b(p.reqencsmimemessages),
        );
        d.push_text(
            "Provision:RequireSignedSMIMEAlgorithm",
            p.reqsignedsmimealgorithm.to_string(),
        );
        d.push_text(
            "Provision:RequireEncryptionSMIMEAlgorithm",
            p.reqencsmimealgorithm.to_string(),
        );
        d.push_text(
            "Provision:AllowSMIMEEncryptionAlgorithmNegotiation",
            p.allowsmimeencalgneg.to_string(),
        );
        d.push_text("Provision:AllowSMIMESoftCerts", b(p.allowsmimesoftcerts));
        d.push_text("Provision:AllowBrowser", b(p.allowbrowser));
        d.push_text("Provision:AllowConsumerEmail", b(p.allowconsumeremail));
        d.push_text("Provision:AllowRemoteDesktop", b(p.allowremotedesktop));
        d.push_text("Provision:AllowInternetSharing", b(p.allowinternetsharing));
        d.push(Element::new("Provision:UnapprovedInROMApplicationList"));
        d.push(Element::new("Provision:ApprovedApplicationList"));
    }
    d
}

pub fn device_info_from(set: &Element) -> DeviceInfo {
    let g = |n: &str| {
        set.child_text(n)
            .map(|s| crate::util::truncate_bytes(&s, 200).to_string())
    };
    DeviceInfo {
        model: g("Settings:Model"),
        imei: g("Settings:IMEI"),
        friendly_name: g("Settings:FriendlyName"),
        os: g("Settings:OS"),
        os_language: g("Settings:OSLanguage"),
        phone_number: g("Settings:PhoneNumber"),
        mobile_operator: g("Settings:MobileOperator"),
        user_agent: g("Settings:UserAgent"),
    }
}

fn new_key() -> u32 {
    rand::thread_rng().gen_range(1_000_000..u32::MAX)
}

pub async fn provision(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let Some(req) = req else {
        return Ok(Reply::Wbxml(
            Element::new("Provision:Provision").with_text("Provision:Status", "2"),
        ));
    };
    let ver = ctx.req.ver();
    let mut resp = Element::new("Provision:Provision").with_text("Provision:Status", "1");

    if let Some(di) = req.child("Settings:DeviceInformation") {
        if let Some(set) = di.child("Settings:Set") {
            db::device_set_info(&ctx.app.db, ctx.dev.id, &device_info_from(set)).await?;
        }
        resp.push(Element::new("Settings:DeviceInformation").with_text("Settings:Status", "1"));
    }

    // ---- remote wipe acknowledgement
    let wipe_ack = req
        .child("Provision:RemoteWipe")
        .map(|rw| (rw, false))
        .or_else(|| {
            req.child("Provision:AccountOnlyRemoteWipe")
                .map(|rw| (rw, true))
        });
    if let Some((rw, account_only)) = wipe_ack {
        let st = rw.child_u32("Provision:Status").unwrap_or(0);
        tracing::warn!(user = %ctx.user(), device = %ctx.req.device_id, status = st, account_only, "device acknowledged remote wipe");
        // Only a wipe that was really sent can be acknowledged; otherwise a client could mark
        // itself as wiped.
        let expected = if account_only {
            db::WIPE_ACCOUNT_REQUESTED
        } else {
            db::WIPE_REQUESTED
        };
        if ctx.dev.wipe_status != expected {
            ctx.status = "unexpected wipe acknowledgement".into();
            return Ok(Reply::Wbxml(
                Element::new("Provision:Provision").with_text("Provision:Status", "2"),
            ));
        }
        if st == 1 {
            let done = if account_only {
                db::WIPE_ACCOUNT_WIPED
            } else {
                db::WIPE_WIPED
            };
            db::device_wipe_done(&ctx.app.db, ctx.dev.id, done).await?;
        }
        db::audit(
            &ctx.app.db,
            ctx.user(),
            if account_only {
                "account_wipe_ack"
            } else {
                "wipe_ack"
            },
            &ctx.req.device_id,
            &ctx.ip,
            &format!("status {st}"),
        )
        .await;
        return Ok(Reply::Wbxml(resp));
    }

    let wipe = match ctx.dev.wipe_status {
        db::WIPE_PENDING | db::WIPE_REQUESTED => {
            Some(("Provision:RemoteWipe", db::WIPE_REQUESTED, false))
        }
        db::WIPE_ACCOUNT_PENDING | db::WIPE_ACCOUNT_REQUESTED => Some((
            "Provision:AccountOnlyRemoteWipe",
            db::WIPE_ACCOUNT_REQUESTED,
            true,
        )),
        _ => None,
    };

    if let Some(pol) = req.path(&["Provision:Policies", "Provision:Policy"]) {
        let ptype = pol.child_text("Provision:PolicyType").unwrap_or_default();
        let mut pe =
            Element::new("Provision:Policy").with_text("Provision:PolicyType", ptype.clone());
        if ptype != "MS-EAS-Provisioning-WBXML" && ptype != "MS-WAP-Provisioning-XML" {
            pe.push_text("Provision:Status", "3");
            resp.push(Element::new("Provision:Policies").with(pe));
            return Ok(Reply::Wbxml(resp));
        }
        if !ctx.s.provisioning.enabled && wipe.is_none() {
            pe.push_text("Provision:Status", "2");
            resp.push(Element::new("Provision:Policies").with(pe));
            return Ok(Reply::Wbxml(resp));
        }
        let policy = ctx.s.policy_for(ctx.user()).clone();
        match pol
            .child_text("Provision:PolicyKey")
            .and_then(|k| k.parse::<u32>().ok())
        {
            None => {
                // phase 1: deliver the policy with a temporary key
                let temp = new_key();
                db::device_set_field(
                    &ctx.app.db,
                    ctx.dev.id,
                    DeviceField::PolicyTempKey,
                    Some(temp as i64),
                    None,
                )
                .await?;
                pe.push_text("Provision:Status", "1");
                pe.push_text("Provision:PolicyKey", temp.to_string());
                let data = if ptype == "MS-WAP-Provisioning-XML" {
                    Element::text(
                        "Provision:Data",
                        format!(
                            "<wap-provisioningdoc><characteristic type=\"SecurityPolicy\"><parm name=\"4131\" value=\"{}\"/><parm name=\"4133\" value=\"1\"/></characteristic></wap-provisioningdoc>",
                            if policy.devpwenabled { 0 } else { 1 }
                        ),
                    )
                } else {
                    Element::new("Provision:Data").with(provision_doc(&policy, ver))
                };
                pe.push(data);
                ctx.status = "policy sent".into();
            }
            Some(key) => {
                // phase 2: acknowledgement
                let client_status = pol.child_u32("Provision:Status").unwrap_or(1);
                // Phase 2 must acknowledge the temporary key issued in phase 1.
                // Accepting an arbitrary/current key when no temporary key exists lets a
                // client skip the policy delivery step.
                let ok_key = ctx.dev.policy_temp_key > 0 && key == ctx.dev.policy_temp_key as u32;
                if !ok_key {
                    pe.push_text("Provision:Status", "5");
                } else if client_status == 1 || (client_status == 2 && ctx.s.provisioning.loose) {
                    let fin = new_key();
                    db::device_set_field(
                        &ctx.app.db,
                        ctx.dev.id,
                        DeviceField::PolicyKey,
                        Some(fin as i64),
                        None,
                    )
                    .await?;
                    db::device_set_field(
                        &ctx.app.db,
                        ctx.dev.id,
                        DeviceField::PolicyTempKey,
                        Some(0),
                        None,
                    )
                    .await?;
                    db::device_set_field(
                        &ctx.app.db,
                        ctx.dev.id,
                        DeviceField::PolicyName,
                        None,
                        Some(&policy.name),
                    )
                    .await?;
                    db::device_set_field(
                        &ctx.app.db,
                        ctx.dev.id,
                        DeviceField::PolicyHash,
                        None,
                        Some(&policy_hash(&policy)),
                    )
                    .await?;
                    pe.push_text("Provision:Status", "1");
                    pe.push_text("Provision:PolicyKey", fin.to_string());
                    ctx.status = "provisioned".into();
                    tracing::info!(user = %ctx.user(), device = %ctx.req.device_id, policy = %policy.name, "device provisioned");
                } else {
                    tracing::warn!(user = %ctx.user(), device = %ctx.req.device_id, client_status, "device could not apply policy");
                    pe.push_text("Provision:Status", "1");
                    pe.push_text("Provision:PolicyKey", "0");
                    ctx.status = format!("device rejected policy ({client_status})");
                }
            }
        }
        resp.push(Element::new("Provision:Policies").with(pe));
    }

    if let Some((tag, requested_status, account_only)) = wipe {
        resp.push(Element::new(tag));
        db::device_set_field(
            &ctx.app.db,
            ctx.dev.id,
            DeviceField::WipeStatus,
            Some(requested_status),
            None,
        )
        .await?;
        db::audit(
            &ctx.app.db,
            "system",
            if account_only {
                "account_wipe_sent"
            } else {
                "wipe_sent"
            },
            &ctx.req.device_id,
            &ctx.ip,
            ctx.user(),
        )
        .await;
        tracing::warn!(user = %ctx.user(), device = %ctx.req.device_id, account_only, "remote wipe command sent to device");
        ctx.status = if account_only {
            "account-only remote wipe sent".into()
        } else {
            "remote wipe sent".into()
        };
    }
    Ok(Reply::Wbxml(resp))
}
