//! Telegram login flow that exposes the delivery metadata returned by Telegram.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use grammers_client::client::PasswordToken;
use grammers_client::session::Session;
use grammers_client::{Client, InvocationError, tl};

use super::{PersistedSession, TelegramConnection, open_connection, open_persisted_session};

const MAX_CODE_SEND_ATTEMPTS: usize = 5;

enum CodeRequest {
    Code(tl::types::auth::SentCode),
    Authorized(tl::enums::auth::Authorization),
}

/// Interactive user authorization. Shows Telegram's selected delivery channel
/// and allows an explicit resend, bounded by MAX_CODE_SEND_ATTEMPTS.
pub(super) async fn login_with<F>(
    api_id: i32,
    api_hash: &str,
    session_path: &Path,
    mut prompt: F,
) -> anyhow::Result<()>
where
    F: FnMut(&str) -> anyhow::Result<String>,
{
    if api_id <= 0 || api_hash.len() != 32 || !api_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Telegram API ID/API hash имеют неверный формат");
    }

    let session = open_persisted_session(session_path)?;
    let connection = open_connection(api_id, session).await?;
    if connection
        .client
        .is_authorized()
        .await
        .context("не удалось проверить авторизацию Telegram")?
    {
        return Ok(());
    }

    let phone = prompt("Телефон Telegram в международном формате (+код страны): ")?
        .trim()
        .to_string();
    if phone.is_empty() {
        bail!("номер телефона Telegram не может быть пустым");
    }
    if !phone.starts_with('+') {
        bail!("номер телефона Telegram должен начинаться с + и кода страны, например +79123456789");
    }

    let request = tl::functions::auth::SendCode {
        phone_number: phone.clone(),
        api_id,
        api_hash: api_hash.to_string(),
        settings: tl::types::CodeSettings {
            allow_flashcall: false,
            current_number: false,
            allow_app_hash: false,
            allow_missed_call: false,
            allow_firebase: false,
            logout_tokens: None,
            token: None,
            app_sandbox: None,
            unknown_number: false,
        }
        .into(),
    };

    let mut sent_code = match invoke_code_request(
        &connection.client,
        &connection._session,
        &request,
    )
    .await?
    {
        CodeRequest::Code(code) => code,
        CodeRequest::Authorized(authorization) => {
            complete_authorization(
                &connection.client,
                &connection._session,
                authorization,
            )
            .await?;
            return Ok(());
        }
    };

    let mut send_attempt = 1;
    loop {
        println!(
            "Запрос кода Telegram: {send_attempt}/{MAX_CODE_SEND_ATTEMPTS}"
        );
        println!("Telegram выбрал способ доставки: {}", delivery_method(&sent_code.r#type));

        if let Some(next_type) = sent_code.next_type.as_ref() {
            let next = next_delivery_method(next_type);
            if let Some(timeout) = sent_code.timeout.filter(|seconds| *seconds > 0) {
                println!(
                    "Если код не придёт, через {timeout} сек. можно запросить повторную отправку: {next}."
                );
            } else {
                println!("Следующий способ повторной отправки: {next}.");
            }
        } else {
            println!("Telegram пока не сообщил альтернативный способ повторной отправки.");
        }

        let code = prompt(
            "Код подтверждения Telegram (Enter: повторить отправку, q: отмена): ",
        )?;
        if code.eq_ignore_ascii_case("q") {
            bail!("авторизация Telegram отменена пользователем");
        }

        if code.is_empty() {
            if send_attempt >= MAX_CODE_SEND_ATTEMPTS {
                bail!(
                    "достигнут лимит повторных запросов кода Telegram ({MAX_CODE_SEND_ATTEMPTS})"
                );
            }
            if sent_code.next_type.is_none() {
                bail!(
                    "Telegram не сообщил следующий способ доставки. Повторную отправку сейчас запросить нельзя; проверьте официальное приложение Telegram на других устройствах"
                );
            }

            if let Some(timeout) = sent_code.timeout.filter(|seconds| *seconds > 0) {
                println!("Ожидание таймера Telegram: {timeout} сек.");
                tokio::time::sleep(Duration::from_secs(timeout as u64)).await;
            }

            let request = tl::functions::auth::ResendCode {
                phone_number: phone.clone(),
                phone_code_hash: sent_code.phone_code_hash.clone(),
                reason: None,
            };
            sent_code = match invoke_code_request(
                &connection.client,
                &connection._session,
                &request,
            )
            .await?
            {
                CodeRequest::Code(code) => code,
                CodeRequest::Authorized(authorization) => {
                    complete_authorization(
                        &connection.client,
                        &connection._session,
                        authorization,
                    )
                    .await?;
                    return Ok(());
                }
            };
            send_attempt += 1;
            continue;
        }

        let sign_in = tl::functions::auth::SignIn {
            phone_number: phone.clone(),
            phone_code_hash: sent_code.phone_code_hash.clone(),
            phone_code: Some(code),
            email_verification: None,
        };

        match connection.client.invoke(&sign_in).await {
            Ok(authorization) => {
                complete_authorization(
                    &connection.client,
                    &connection._session,
                    authorization,
                )
                .await?;
                return Ok(());
            }
            Err(error) if error.is("SESSION_PASSWORD_NEEDED") => {
                let password_info: tl::types::account::Password = connection
                    .client
                    .invoke(&tl::functions::account::GetPassword {})
                    .await
                    .context("не удалось получить параметры двухэтапной проверки Telegram")?;
                let prompt_text = match password_info.hint.as_deref() {
                    Some(hint) if !hint.is_empty() => {
                        format!("Пароль двухэтапной проверки Telegram (подсказка: {hint}): ")
                    }
                    _ => "Пароль двухэтапной проверки Telegram: ".to_string(),
                };
                let password = prompt(&prompt_text)?;
                if password.is_empty() {
                    bail!("пароль двухэтапной проверки Telegram не может быть пустым");
                }
                connection
                    .client
                    .check_password(PasswordToken::new(password_info), password)
                    .await
                    .context("Telegram отклонил пароль двухэтапной проверки")?;
                return Ok(());
            }
            Err(error) if error.is("PHONE_CODE_INVALID") => {
                println!("Telegram отклонил код. Проверьте его и попробуйте ещё раз.");
            }
            Err(error) if error.is("PHONE_CODE_EXPIRED") => {
                println!("Срок действия кода истёк. Нажмите Enter для повторного запроса.");
            }
            Err(error) if error.is("PHONE_NUMBER_UNOCCUPIED") => {
                bail!("этот номер Telegram ещё не зарегистрирован; maxfetch не создаёт новые аккаунты");
            }
            Err(error) => {
                return Err(error).context("не удалось войти в Telegram");
            }
        }
    }
}

async fn invoke_code_request<R>(
    client: &Client,
    session: &PersistedSession,
    request: &R,
) -> anyhow::Result<CodeRequest>
where
    R: tl::RemoteCall<Return = tl::enums::auth::SentCode>,
{
    let response = match client.invoke(request).await {
        Ok(response) => response,
        Err(InvocationError::Rpc(error)) if error.code == 303 => {
            let dc_id = error
                .value
                .context("Telegram вернул перенаправление без номера дата-центра")?
                as i32;
            session
                .set_home_dc_id(dc_id)
                .await
                .context("не удалось переключить дата-центр Telegram")?;
            client
                .invoke(request)
                .await
                .context("не удалось повторить запрос Telegram после смены дата-центра")?
        }
        Err(error) => return Err(error).context("Telegram не смог отправить код подтверждения"),
    };

    match response {
        tl::enums::auth::SentCode::Code(code) => Ok(CodeRequest::Code(code)),
        tl::enums::auth::SentCode::Success(success) => {
            Ok(CodeRequest::Authorized(success.authorization))
        }
        tl::enums::auth::SentCode::PaymentRequired(payment) => bail!(
            "Telegram требует оплату для входа; поддержка: {}",
            payment.support_email_address
        ),
    }
}

async fn complete_authorization(
    client: &Client,
    session: &PersistedSession,
    authorization: tl::enums::auth::Authorization,
) -> anyhow::Result<()> {
    let tl::enums::auth::Authorization::Authorization(authorization) = authorization else {
        bail!("этот номер Telegram требует регистрации; maxfetch не создаёт новые аккаунты");
    };

    let update_state = client
        .invoke(&tl::functions::updates::GetState {})
        .await
        .ok();

    let tl::enums::User::User(user) = authorization.user else {
        bail!("Telegram вернул неполные данные профиля после авторизации");
    };

    session
        .cache_peer(grammers_client::session::types::PeerInfo::User {
            id: user.id,
            auth: user.access_hash,
            bot: Some(user.bot),
            is_self: Some(true),
        })
        .await
        .context("не удалось сохранить сведения профиля Telegram")?;

    if let Some(tl::enums::updates::State::State(state)) = update_state {
        session
            .set_update_state(grammers_client::session::types::UpdateState::All(
                grammers_client::session::types::UpdatesState {
                    pts: state.pts,
                    qts: state.qts,
                    date: state.date,
                    seq: state.seq,
                    channels: Vec::new(),
                },
            ))
            .await
            .context("не удалось сохранить состояние обновлений Telegram")?;
    }

    Ok(())
}

fn delivery_method(method: &tl::enums::auth::SentCodeType) -> &'static str {
    match method {
        tl::enums::auth::SentCodeType::App(_) => {
            "в служебное сообщение в приложении Telegram на другом устройстве"
        }
        tl::enums::auth::SentCodeType::Sms(_) => "в SMS",
        tl::enums::auth::SentCodeType::Call(_) => "автоматический телефонный звонок",
        tl::enums::auth::SentCodeType::FlashCall(_) => "входящий звонок для проверки номера",
        tl::enums::auth::SentCodeType::MissedCall(_) => "контрольный пропущенный звонок",
        tl::enums::auth::SentCodeType::EmailCode(_) => "на электронную почту",
        tl::enums::auth::SentCodeType::SetUpEmailRequired(_) => {
            "настройка электронной почты перед отправкой кода"
        }
        tl::enums::auth::SentCodeType::FragmentSms(_) => "в SMS через Fragment",
        tl::enums::auth::SentCodeType::FirebaseSms(_) => "в SMS через Firebase",
        tl::enums::auth::SentCodeType::SmsWord(_) => "в SMS с кодовым словом",
        tl::enums::auth::SentCodeType::SmsPhrase(_) => "в SMS с кодовой фразой",
    }
}

fn next_delivery_method(method: &tl::enums::auth::CodeType) -> &'static str {
    match method {
        tl::enums::auth::CodeType::Sms => "SMS",
        tl::enums::auth::CodeType::Call => "телефонный звонок",
        tl::enums::auth::CodeType::FlashCall => "входящий звонок",
        tl::enums::auth::CodeType::MissedCall => "пропущенный звонок",
        tl::enums::auth::CodeType::FragmentSms => "SMS через Fragment",
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_CODE_SEND_ATTEMPTS, delivery_method, next_delivery_method};
    use grammers_client::tl;

    #[test]
    fn delivery_labels_cover_telegram_code_types() {
        assert_eq!(
            delivery_method(&tl::enums::auth::SentCodeType::App(
                tl::types::auth::SentCodeTypeApp { length: 5 }
            )),
            "в служебное сообщение в приложении Telegram на другом устройстве"
        );
        assert_eq!(
            delivery_method(&tl::enums::auth::SentCodeType::Sms(
                tl::types::auth::SentCodeTypeSms { length: 5 }
            )),
            "в SMS"
        );
        assert_eq!(
            next_delivery_method(&tl::enums::auth::CodeType::Sms),
            "SMS"
        );
    }

    #[test]
    fn code_send_attempt_limit_is_five() {
        assert_eq!(MAX_CODE_SEND_ATTEMPTS, 5);
    }
}
