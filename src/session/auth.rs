use super::{NativeSession, check_label, identity, start};
use crate::Config;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use grammers_client::{
    Client, InvocationError, SignInError,
    client::PasswordToken,
    peer::User,
    sender::SenderPoolFatHandle,
    tl::{enums as e, functions as f},
};
use grammers_session::updates::UpdatesLike;
use qrcode::{QrCode, render::unicode::Dense1x2};
use std::{io::IsTerminal, time::Duration};
use tokio::{sync::mpsc::Receiver, time::timeout};

async fn secret(prompt: &'static str) -> Result<String> {
    let value = tokio::task::spawn_blocking(move || rpassword::prompt_password(prompt))
        .await?
        .context("LOGIN_FAILED: a private terminal is required")?;
    ensure!(!value.is_empty(), "LOGIN_FAILED: empty input");
    Ok(value)
}

async fn password(client: &Client, token: PasswordToken) -> Result<User> {
    let value = secret("Telegram two-step verification password: ").await?;
    client
        .check_password(token, value)
        .await
        .map_err(|err| match err {
            SignInError::InvalidPassword(_) => anyhow::anyhow!("LOGIN_FAILED: invalid password"),
            _ => anyhow::anyhow!("LOGIN_FAILED: could not complete two-step verification"),
        })
}

async fn by_phone(client: &Client, phone: &str, hash: &str) -> Result<User> {
    ensure!(
        !phone.trim().is_empty(),
        "LOGIN_FAILED: a phone number is required"
    );
    let token = client.request_login_code(phone.trim(), hash).await?;
    let code = secret("Telegram verification code: ").await?;
    match client.sign_in(&token, code.trim()).await {
        Ok(me) => Ok(me),
        Err(SignInError::PasswordRequired(token)) => password(client, token).await,
        Err(SignInError::InvalidCode) => {
            bail!("LOGIN_FAILED: invalid or expired verification code")
        }
        Err(SignInError::SignUpRequired) => {
            bail!("LOGIN_FAILED: sign up in an official Telegram client first")
        }
        Err(_) => bail!("LOGIN_FAILED: Telegram could not complete sign-in"),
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
            if accepted(&u) {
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
        let old = handle.session.home_dc_id()?;
        handle.disconnect_from_dc(old);
        handle.session.set_home_dc_id(migration.dc_id).await?;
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
) -> Result<User> {
    ensure!(
        std::io::stderr().is_terminal(),
        "LOGIN_FAILED: show the QR code in a private terminal"
    );
    loop {
        match qr_token(client, handle, hash).await {
            Ok(e::auth::LoginToken::Token(t)) => scan(&mut rx, &t.token, t.expires).await?,
            Ok(e::auth::LoginToken::Success(s)) => {
                let e::auth::Authorization::Authorization(auth) = s.authorization else {
                    bail!("LOGIN_FAILED: sign up in an official Telegram client first");
                };
                return Ok(User::from_raw(client, auth.user));
            }
            Err(err) if err.is("SESSION_PASSWORD_NEEDED") => {
                let info = client.invoke(&f::account::GetPassword {}).await?;
                return password(client, PasswordToken::new(info.into())).await;
            }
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
    if session.has_auth_key()? {
        let (client, _, _) = start(&session, api_id, false);
        if client.is_authorized().await? {
            identity(cfg, label, &session, client.get_me().await?).await?;
            return Ok(());
        }
        client.disconnect();
        session = session.fresh().await?;
    }

    let hash = cfg.api_hash(label)?;
    let (client, handle, updates) = start(&session, api_id, false);
    let user = match phone {
        Some(number) => by_phone(&client, number, hash).await?,
        None => by_qr(&client, &handle, updates, hash).await?,
    };
    if let Err(err) = identity(cfg, label, &session, user).await {
        // Revoke only a new authorization we cannot safely keep.
        if client.sign_out().await.is_err() {
            eprintln!("Remove the new authorization under Telegram > Settings > Devices.");
        }
        return Err(err);
    }
    Ok(())
}
