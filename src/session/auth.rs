use super::{NativeSession, check_label, identity, start};
use crate::Config;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use grammers_client::{
    Client, InvocationError, SignInError,
    client::PasswordToken,
    peer::User,
    sender::SenderPoolFatHandle,
    tl::{enums as e, functions as f, types as t},
};
use grammers_session::{
    Session,
    types::{UpdateState, UpdatesState},
    updates::UpdatesLike,
};
use qrcode::{QrCode, render::unicode::Dense1x2};
use std::{io::IsTerminal, time::Duration};
use tokio::{sync::mpsc::Receiver, task::JoinSet, time::timeout};

async fn secret(prompt: &'static str) -> Result<String> {
    let value = tokio::task::spawn_blocking(move || rpassword::prompt_password(prompt))
        .await?
        .context("LOGIN_FAILED: a private terminal is required")?;
    ensure!(!value.is_empty(), "LOGIN_FAILED: empty input");
    Ok(value)
}

fn password_token(info: t::account::Password) -> Result<PasswordToken> {
    // check_password unwraps these fields and panics on an unknown algorithm.
    ensure!(
        info.has_password
            && matches!(info.current_algo, Some(ref algo) if !matches!(algo, e::PasswordKdfAlgo::Unknown))
            && info.srp_id.is_some()
            && info.srp_b.as_ref().is_some_and(|b| !b.is_empty()),
        "LOGIN_FAILED: unsupported or incomplete two-step verification challenge"
    );
    Ok(PasswordToken::new(info))
}

async fn password(client: &Client) -> Result<User> {
    let info = client.invoke(&f::account::GetPassword {}).await?;
    let token = password_token(info.into())?;
    let value = secret("Telegram two-step verification password: ").await?;
    client
        .check_password(token, value)
        .await
        .map_err(|err| match err {
            SignInError::InvalidPassword(_) => anyhow::anyhow!("LOGIN_FAILED: invalid password"),
            _ => anyhow::anyhow!("LOGIN_FAILED: could not complete two-step verification"),
        })
}

async fn migrate(handle: &SenderPoolFatHandle, dc: i32) -> Result<(), InvocationError> {
    let old = handle.session.home_dc_id()?;
    if dc == old || handle.session.dc_option(dc)?.is_none() {
        return Err(InvocationError::InvalidDc);
    }
    // The pool marks a sender as home when connecting, so switch before
    // importing the token or requesting the phone code on the new DC.
    if !handle.disconnect_from_dc(old) {
        return Err(InvocationError::Dropped("login sender stopped"));
    }
    handle.session.set_home_dc_id(dc).await?;
    Ok(())
}

async fn by_phone(
    client: &Client,
    handle: &SenderPoolFatHandle,
    phone: &str,
    hash: &str,
) -> Result<e::auth::Authorization> {
    let phone = phone.trim();
    ensure!(
        !phone.is_empty(),
        "LOGIN_FAILED: a phone number is required"
    );
    // grammers 0.12's request_login_code panics on sentCodeSuccess and
    // sentCodePaymentRequired. LoginToken's fields are private.
    let request = f::auth::SendCode {
        phone_number: phone.to_owned(),
        api_id: handle.api_id,
        api_hash: hash.to_owned(),
        settings: t::CodeSettings {
            allow_flashcall: false,
            current_number: false,
            allow_app_hash: false,
            allow_missed_call: false,
            allow_firebase: false,
            unknown_number: false,
            logout_tokens: None,
            token: None,
            app_sandbox: None,
        }
        .into(),
    };
    let sent = match client.invoke(&request).await {
        Err(InvocationError::Rpc(err)) if err.code == 303 => {
            let dc = err
                .value
                .and_then(|dc| i32::try_from(dc).ok())
                .context("LOGIN_FAILED: invalid datacenter migration")?;
            migrate(handle, dc).await?;
            client.invoke(&request).await?
        }
        result => result?,
    };
    finish_phone(client, request.phone_number, sent).await
}

async fn finish_phone(
    client: &Client,
    phone_number: String,
    sent: e::auth::SentCode,
) -> Result<e::auth::Authorization> {
    let sent = match sent {
        e::auth::SentCode::Success(success) => return Ok(success.authorization),
        e::auth::SentCode::PaymentRequired(_) => {
            bail!("LOGIN_FAILED: Telegram requires payment for this code. Try QR login")
        }
        e::auth::SentCode::Code(sent) => sent,
    };
    let (phone_code, email_verification) = match sent.r#type {
        e::auth::SentCodeType::SetUpEmailRequired(_) => {
            bail!("LOGIN_FAILED: set up email in an official Telegram client first")
        }
        e::auth::SentCodeType::EmailCode(_) => {
            let code = secret("Telegram email verification code: ").await?;
            (
                None,
                Some(
                    t::EmailVerificationCode {
                        code: code.trim().to_owned(),
                    }
                    .into(),
                ),
            )
        }
        _ => {
            let code = secret("Telegram verification code: ").await?;
            (Some(code.trim().to_owned()), None)
        }
    };
    match client
        .invoke(&f::auth::SignIn {
            phone_number,
            phone_code_hash: sent.phone_code_hash,
            phone_code,
            email_verification,
        })
        .await
    {
        Err(err) if err.is("PHONE_CODE_*") || err.is("EMAIL_VERIFY_CODE_INVALID") => {
            bail!("LOGIN_FAILED: invalid or expired verification code")
        }
        result => Ok(result?),
    }
}

pub(super) fn accepted(update: &UpdatesLike) -> bool {
    let has_token = |items: &[e::Update]| items.iter().any(|u| matches!(u, e::Update::LoginToken));
    match update {
        UpdatesLike::Updates(e::Updates::UpdateShort(u)) => {
            matches!(u.update, e::Update::LoginToken)
        }
        UpdatesLike::Updates(e::Updates::Updates(u)) => has_token(&u.updates),
        UpdatesLike::Updates(e::Updates::Combined(u)) => has_token(&u.updates),
        _ => false,
    }
}

async fn scan(rx: &mut Receiver<UpdatesLike>, token: &[u8], expires: i32) -> Result<()> {
    let url = format!("tg://login?token={}", URL_SAFE_NO_PAD.encode(token));
    let code = QrCode::new(url.as_bytes())?.render::<Dense1x2>().build();
    eprintln!("Telegram > Settings > Devices > Link Desktop Device\n\x1b[30;107m{code}\x1b[0m");
    let seconds = (i64::from(expires) - chrono::Utc::now().timestamp()).max(1) as u64;
    let event = timeout(Duration::from_secs(seconds), async {
        while let Some(u) = rx.recv().await {
            if accepted(&u) || matches!(u, UpdatesLike::ConnectionClosed) {
                return true;
            }
        }
        false
    })
    .await;
    // On expiry Telegram issues a fresh token. On acceptance a second export
    // returns the authorization or the datacenter to import it into.
    ensure!(event != Ok(false), "LOGIN_FAILED: Telegram disconnected");
    Ok(())
}

async fn qr_token(
    client: &Client,
    handle: &SenderPoolFatHandle,
    hash: &str,
) -> Result<e::auth::LoginToken, InvocationError> {
    let reply = client
        .invoke(&f::auth::ExportLoginToken {
            api_id: handle.api_id,
            api_hash: hash.to_owned(),
            except_ids: Vec::new(),
        })
        .await?;
    if let e::auth::LoginToken::MigrateTo(migration) = reply {
        migrate(handle, migration.dc_id).await?;
        client
            .invoke(&f::auth::ImportLoginToken {
                token: migration.token,
            })
            .await
    } else {
        Ok(reply)
    }
}

async fn by_qr(
    client: &Client,
    handle: &SenderPoolFatHandle,
    mut rx: Receiver<UpdatesLike>,
    hash: &str,
) -> Result<e::auth::Authorization> {
    ensure!(
        std::io::stderr().is_terminal(),
        "LOGIN_FAILED: show the QR code in a private terminal"
    );
    loop {
        match qr_token(client, handle, hash).await {
            Ok(e::auth::LoginToken::Token(t)) => scan(&mut rx, &t.token, t.expires).await?,
            Ok(e::auth::LoginToken::Success(s)) => return Ok(s.authorization),
            Err(err) if err.is("AUTH_TOKEN_EXPIRED") => continue,
            Err(err) => return Err(err.into()),
            Ok(e::auth::LoginToken::MigrateTo(_)) => {
                bail!("LOGIN_FAILED: repeated datacenter migration")
            }
        }
    }
}

pub async fn login(cfg: &Config, label: &str, phone: Option<&str>) -> Result<()> {
    check_label(cfg, label)?;
    let api_id = cfg.api_id(label)?;
    let mut session = NativeSession::open(cfg.session_path(label), true).await?;
    let mut tasks = JoinSet::new();
    if session.has_auth_key()? {
        let (client, _, _) = start(&session, api_id, false, &mut tasks);
        if client.is_authorized().await? {
            identity(cfg, label, &session, client.get_me().await?).await?;
            tasks.shutdown().await;
            return Ok(());
        }
        tasks.shutdown().await;
    }

    let hash = cfg.api_hash(label)?;
    session = session.fresh().await?;
    let (client, handle, updates) = start(&session, api_id, false, &mut tasks);
    let result = match phone {
        Some(number) => by_phone(&client, &handle, number, hash).await,
        None => by_qr(&client, &handle, updates, hash).await,
    };
    let user = match result {
        Ok(e::auth::Authorization::Authorization(auth)) => {
            // Match grammers' complete_login for both raw login paths. Without
            // a starting position, updates before the first serve can be lost.
            if let Ok(e::updates::State::State(s)) = client.invoke(&f::updates::GetState {}).await {
                session
                    .set_update_state(UpdateState::All(UpdatesState {
                        pts: s.pts,
                        qts: s.qts,
                        date: s.date,
                        seq: s.seq,
                        channels: Vec::new(),
                    }))
                    .await?;
            }
            User::from_raw(&client, auth.user)
        }
        Ok(e::auth::Authorization::SignUpRequired(_)) => {
            bail!("LOGIN_FAILED: sign up in an official Telegram client first")
        }
        Err(err)
            if err
                .downcast_ref::<InvocationError>()
                .is_some_and(|e| e.is("SESSION_PASSWORD_NEEDED")) =>
        {
            password(&client).await?
        }
        Err(err) => return Err(err),
    };
    if let Err(err) = identity(cfg, label, &session, user).await {
        // Revoke only a new authorization we cannot safely keep.
        if client.sign_out().await.is_err() {
            eprintln!("Remove the new authorization under Telegram > Settings > Devices.");
        }
        return Err(err);
    }
    tasks.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::SenderPool;
    use grammers_session::storages::MemorySession;
    use std::sync::Arc;

    #[tokio::test]
    async fn migration_changes_home_only_for_known_dc_with_live_pool() -> Result<()> {
        let session = Arc::new(MemorySession::default());
        let pool = SenderPool::new(session.clone(), 1);
        let old = session.home_dc_id()?;
        let target = if old == 4 { 2 } else { 4 };
        assert!(migrate(&pool.handle, i32::MAX).await.is_err());
        assert_eq!(session.home_dc_id()?, old);
        // The disconnect is only queued. No runner or network is needed.
        migrate(&pool.handle, target).await?;
        assert_eq!(session.home_dc_id()?, target);
        assert!(migrate(&pool.handle, target).await.is_err());
        drop(pool.runner);
        assert!(migrate(&pool.handle, old).await.is_err());
        assert_eq!(session.home_dc_id()?, target);
        Ok(())
    }

    #[tokio::test]
    async fn immediate_phone_results_need_no_code_or_payment() -> Result<()> {
        let client = crate::Account::offline("test", 7).client;
        let success = t::auth::SentCodeSuccess {
            authorization: t::auth::Authorization {
                setup_password_required: false,
                otherwise_relogin_days: None,
                tmp_sessions: None,
                future_auth_token: None,
                user: t::UserEmpty { id: 7 }.into(),
            }
            .into(),
        };
        let result = finish_phone(&client, String::new(), success.into()).await?;
        assert!(matches!(result, e::auth::Authorization::Authorization(a) if a.user.id() == 7));
        let payment = t::auth::SentCodePaymentRequired {
            store_product: String::new(),
            phone_code_hash: "sensitive".into(),
            support_email_address: String::new(),
            support_email_subject: String::new(),
            premium_days: 0,
            currency: String::new(),
            amount: 0,
        };
        let err = finish_phone(&client, String::new(), payment.into())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("payment"));
        assert!(!format!("{err:#}").contains("sensitive"));
        Ok(())
    }

    #[test]
    fn incomplete_or_unknown_password_challenges_fail_before_prompting() {
        let mut info = t::account::Password {
            has_recovery: false,
            has_secure_values: false,
            has_password: false,
            current_algo: None,
            srp_b: None,
            srp_id: None,
            hint: None,
            email_unconfirmed_pattern: None,
            new_algo: e::PasswordKdfAlgo::Unknown,
            new_secure_algo: e::SecurePasswordKdfAlgo::Unknown,
            secure_random: Vec::new(),
            pending_reset_date: None,
            login_email_pattern: None,
        };
        assert!(password_token(info.clone()).is_err());
        info.has_password = true;
        info.current_algo = Some(e::PasswordKdfAlgo::Unknown);
        info.srp_id = Some(1);
        info.srp_b = Some(vec![1]);
        assert!(password_token(info).is_err());
    }
}
