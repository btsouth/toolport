//! Reviewed imports retain values in the vault and definitions in the registry.
use crate::{
    registry::{self, ServerEntry},
    secrets,
};
use serde::{Serialize, Serializer};

const VAULT_FAILURE: &str =
    "Keychain unavailable. Unlock it and retry importing. Client config unchanged.";

/// Whether `error` is a reviewed import's vault write failing (it names no cause).
pub(crate) fn is_vault_failure(error: &str) -> bool {
    error.contains(VAULT_FAILURE)
}

/// A remote connection consumes headers and bearer credentials, not a process environment.
pub(crate) fn remote_row_allowed(
    key: &str,
    reference: bool,
    headers: Option<&serde_json::Value>,
    bearer_env: Option<&str>,
) -> bool {
    key == secrets::HTTP_AUTH_KEY
        || (key == secrets::IMPORTED_URL_KEY && !reference)
        || key.eq_ignore_ascii_case("authorization")
        || bearer_env == Some(key)
        || header_row(headers, key)
}

pub(crate) fn header_row(headers: Option<&serde_json::Value>, key: &str) -> bool {
    headers
        .and_then(serde_json::Value::as_array)
        .is_some_and(|headers| {
            headers
                .iter()
                .any(|header| header["key"] == key || header["env"] == key)
        })
}

pub(crate) fn bearer_env(definition: &serde_json::Value) -> Option<&str> {
    ["bearerTokenEnvVar", "bearer_token_env_var"]
        .iter()
        .find_map(|field| {
            definition
                .get(field)?
                .as_str()
                .filter(|key| !key.is_empty())
        })
}

pub(crate) fn provided(value: &str) -> bool {
    let value = value.trim();
    static PLACEHOLDER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^(\$\{[A-Za-z_][A-Za-z0-9_]*\}|<(?i:your[-_ ]|replace[-_ ])[A-Za-z0-9_ -]+>)$",
        )
        .unwrap()
    });
    !value.is_empty()
        && !PLACEHOLDER.is_match(value)
        && !matches!(
            value.to_ascii_uppercase().as_str(),
            "YOUR_API_KEY" | "YOUR_TOKEN" | "REPLACE_ME"
        )
}

const SECRET_NAMES: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASS",
    "AUTH",
    "CREDENTIAL",
    "BEARER",
    "COOKIE",
    "PRIVATE",
    "PAT",
];

pub(crate) fn secret_url_name(value: &str) -> bool {
    value
        .to_ascii_uppercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECRET_NAMES.contains(&word))
}

/// Whether the last word of `key` is the credential word `secret_env` matches
/// (`API_KEY`, `DB_PASSWORD`, `AUTHORIZATION`), rather than a word that
/// qualifies one (`TOKEN_TYPE`, `AUTH_METHOD`, `API_KEY_ID`).
pub(crate) fn secret_word_is_last(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    let Some(last) = key
        .split(|c: char| !c.is_ascii_alphanumeric())
        .rfind(|word| !word.is_empty())
    else {
        return false;
    };
    last == "PAT"
        || (!matches!(last, "KEYBOARD" | "MONKEY" | "COMPASS")
            && SECRET_NAMES
                .iter()
                .filter(|needle| **needle != "PAT")
                .any(|needle| last.contains(needle)))
}

pub(crate) fn secret_env(key: &str, value: Option<&str>) -> bool {
    let key = key.to_ascii_uppercase();
    if key == "PATH" {
        return false;
    }
    let words = key.split(|c: char| !c.is_ascii_alphanumeric());
    let by_name = words.clone().any(|word| word == "PAT")
        || words
            .filter(|word| !matches!(*word, "KEYBOARD" | "MONKEY" | "COMPASS"))
            .any(|word| {
                SECRET_NAMES
                    .iter()
                    .filter(|needle| **needle != "PAT")
                    .any(|needle| word.contains(needle))
            });
    let Some(value) = value else {
        return by_name;
    };
    if by_name {
        // An empty or placeholder value is a credential still to be filled in.
        if !provided(value) {
            return true;
        }
        // A switch or flag (`AUTH_ENABLED=true`, `NODE_TLS_REJECT_UNAUTHORIZED=0`)
        // is a setting: vaulting it would redact every `true` or `0` in output.
        if switch_value(value) {
            return false;
        }
        // `API_KEY`, `DB_PASSWORD`, `DB_PASSWORD_PROD`, `SMTP_PASSWORD_2`: the
        // name alone is enough unless the trailing word is a known non-secret
        // setting qualifier (`TOKEN_TYPE`, `AUTH_METHOD`, `KEY_FILE`, `GIT_AUTHOR_NAME`).
        if secret_word_is_last(&key) || !has_setting_suffix(&key) {
            return true;
        }
        // Known setting qualifiers still vault values that look like credentials.
        let trimmed = value.trim();
        if crate::secret_refs::credential_shaped(trimmed)
            && crate::secret_refs::looks_random(trimmed)
            || ["Bearer ", "Basic ", "Token "].iter().any(|scheme| {
                trimmed.len() > scheme.len()
                    && trimmed
                        .get(..scheme.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            })
        {
            return true;
        }
    }
    let trimmed = value.trim();
    if ["sk-", "ghp_", "github_pat_", "xox", "AKIA", "-----BEGIN"]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return true;
    }
    static PASSWORD: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(password|pwd)\s*=").unwrap());
    if url::Url::parse(value).is_ok_and(|url| {
        !url.username().is_empty() || url.password().is_some() || url.query().is_some()
    }) || PASSWORD.is_match(value)
        || value.len() >= 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }
    if value.len() < 20 || value.contains(char::is_whitespace) {
        return false;
    }
    let mut counts = std::collections::HashMap::new();
    for byte in value.bytes() {
        *counts.entry(byte).or_insert(0usize) += 1;
    }
    let entropy = counts
        .values()
        .map(|count| {
            let p = *count as f64 / value.len() as f64;
            -p * p.log2()
        })
        .sum::<f64>();
    entropy >= 4.0
}

/// A trailing word that turns a credential-named env var into a non-secret setting
/// (`TOKEN_TYPE`, `AUTH_METHOD`, `KEY_FILE`, `GIT_AUTHOR_NAME`), as opposed to an
/// environment or slot suffix (`DB_PASSWORD_PROD`, `API_KEY_DEV`, `SMTP_PASSWORD_2`).
fn has_setting_suffix(key: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "TYPE",
        "METHOD",
        "MODE",
        "TTL",
        "TIMEOUT",
        "EXPIRY",
        "FILE",
        "PATH",
        "DIR",
        "URL",
        "URI",
        "HOST",
        "PORT",
        "ID",
        "NAME",
        "ENABLED",
        "DISABLED",
        "REQUIRED",
        "PARALLELISM",
        "FORMAT",
        "SCOPE",
        "SCOPES",
        "ISSUER",
        "AUDIENCE",
        "PROVIDER",
        "SCHEME",
        "ALGORITHM",
    ];
    let Some(last) = key
        .split(|c: char| !c.is_ascii_alphanumeric())
        .rfind(|word| !word.is_empty())
    else {
        return false;
    };
    SUFFIXES.contains(&last)
}

/// A switch, flag or tiny count, never a credential on its own.
fn switch_value(value: &str) -> bool {
    const SWITCHES: [&str; 15] = [
        "0", "1", "-1", "true", "false", "yes", "no", "on", "off", "y", "n", "enabled", "disabled",
        "null", "none",
    ];
    let value = value.trim();
    SWITCHES.iter().any(|word| value.eq_ignore_ascii_case(word))
}

/// Vault changes are prepared before registry/config locks and undone on every error.
#[derive(Default)]
pub(crate) struct VaultWrites {
    receipts: Vec<VaultReceipt>,
}
struct VaultReceipt {
    id: String,
    key: String,
    previous: Option<String>,
    written: Option<String>,
}

impl VaultWrites {
    pub(crate) fn write(&mut self, id: &str, key: &str, value: &str) -> Result<(), String> {
        let previous = secrets::get_vault_secret_result(id, key).map_err(|_| VAULT_FAILURE)?;
        self.receipts.push(VaultReceipt {
            id: id.into(),
            key: key.into(),
            previous,
            written: Some(value.into()),
        });
        secrets::set_secret(id, key, value).map_err(|_| VAULT_FAILURE.to_string())?;
        crate::clients::backup_storage::register(id, key, value);
        Ok(())
    }
    /// Clear a slot the edited registry still declares under a new row
    /// identity. The old value must not become that row's credential.
    pub(crate) fn clear(&mut self, id: &str, key: &str) -> Result<(), String> {
        let previous = secrets::get_vault_secret_result(id, key).map_err(|_| VAULT_FAILURE)?;
        if previous.is_some() {
            self.receipts.push(VaultReceipt {
                id: id.into(),
                key: key.into(),
                previous,
                written: None,
            });
            secrets::delete_secret(id, key).map_err(|_| VAULT_FAILURE.to_string())?;
        }
        Ok(())
    }
    pub(crate) fn keep(&mut self) {
        self.receipts.clear();
    }
    pub(crate) fn keep_servers(&mut self, retained: &std::collections::BTreeSet<String>) {
        self.receipts
            .retain(|receipt| !retained.contains(&receipt.id));
    }
    fn rollback(&mut self) -> Result<(), String> {
        let mut failed = false;
        for VaultReceipt {
            id,
            key,
            previous,
            written,
        } in self.receipts.drain(..).rev()
        {
            match secrets::get_vault_secret_result(&id, &key) {
                Ok(current) if current == written => {
                    let result = match previous {
                        Some(value) => secrets::set_secret(&id, &key, &value),
                        None => secrets::delete_secret(&id, &key),
                    };
                    failed |= result.is_err();
                }
                Ok(current) if current == previous => {}
                _ => failed = true,
            }
        }
        if failed {
            Err("Could not undo every keychain change. Unlock Credentials and review before retrying.".into())
        } else {
            Ok(())
        }
    }
}
pub(crate) fn transaction<T>(
    action: impl FnOnce(&mut VaultWrites) -> Result<T, String>,
) -> Result<T, String> {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            crate::clients::backup_storage::clear();
        }
    }
    let _clear = Clear;
    let mut writes = VaultWrites::default();
    match action(&mut writes) {
        Ok(result) => Ok(result),
        Err(error) => match writes.rollback() {
            Ok(()) => Err(error),
            Err(rollback) => Err(format!("{error} {rollback}")),
        },
    }
}

/// True for `agent-inception.com` and its subdomains, which hand out secret
/// world links as `/mcp/<code>` capability URLs.
pub(crate) fn is_agent_inception_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("agent-inception.com")
        || host
            .len()
            .checked_sub("agent-inception.com".len() + 1)
            .is_some_and(|idx| {
                host.as_bytes()[idx] == b'.'
                    && host[idx + 1..].eq_ignore_ascii_case("agent-inception.com")
            })
}

/// Non-empty secret path segments on hosted capability URLs (such as `<code>`
/// in `https://agent-inception.com/mcp/<code>`). Only `http`/`https` URLs match;
/// `url::Url` normalizes dot segments before `path_segments()` is read.
pub(crate) fn capability_url_path_segments(url: &url::Url) -> Vec<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Vec::new();
    }
    let Some(host) = url.host_str() else {
        return Vec::new();
    };
    if !is_agent_inception_host(host) {
        return Vec::new();
    }
    let mut segments = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty());
    if !segments
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("mcp"))
    {
        return Vec::new();
    }
    segments.map(str::to_string).collect()
}

pub(crate) fn secret_url_path(url: &url::Url) -> bool {
    if !capability_url_path_segments(url).is_empty() {
        return true;
    }
    let mut after_secret_name = false;
    url.path_segments().into_iter().flatten().any(|segment| {
        let decoded = url::form_urlencoded::parse(format!("v={segment}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        let secret = after_secret_name
            || registry::arg_looks_secret(&decoded)
            || secret_env("", Some(&decoded));
        after_secret_name = secret_url_name(&decoded);
        secret
    })
}

pub(crate) fn shown_url(value: &str) -> String {
    let Ok(mut url) = url::Url::parse(value) else {
        return "<endpoint URL>".into();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    if secret_url_path(&url) {
        url.set_path("/");
    }
    url.to_string()
}

pub(crate) fn shown_args(args: &[String]) -> Vec<String> {
    args.iter()
        .zip(registry::secret_arg_mask(args))
        .map(|(arg, secret)| {
            if secret {
                "<launch-input>".into()
            } else {
                arg.clone()
            }
        })
        .collect()
}

pub(crate) fn serialize_args<S: Serializer>(
    value: &[String],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    shown_args(value).serialize(serializer)
}
pub(crate) fn serialize_url<S: Serializer>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.as_deref().map(shown_url).serialize(serializer)
}
pub(crate) fn serialize_command<S: Serializer>(
    value: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value
        .as_ref()
        .map(|v| {
            if registry::arg_looks_secret(v) {
                "<command>"
            } else {
                v
            }
        })
        .serialize(serializer)
}

pub(crate) struct Import {
    pub entry: ServerEntry,
    values: Vec<(String, Option<String>)>,
    pub(crate) skipped_env: Vec<String>,
}

impl Import {
    fn required(&self, key: &str) -> bool {
        self.entry.launch.as_ref().is_none_or(|launch| {
            launch
                .inputs
                .iter()
                .find(|input| input.key == key)
                .map(|input| input.required)
                .unwrap_or_else(|| launch.required_env.iter().any(|env| env == key))
        })
    }

    /// The value this import stores under `key`, if it has one.
    pub(crate) fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(name, _)| name == key)
            .and_then(|(_, value)| value.as_deref())
    }

    pub(crate) fn review_credentials(&self) -> Vec<(String, bool, bool, bool)> {
        self.values
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    true,
                    value.as_deref().is_some_and(provided),
                    self.required(key),
                )
            })
            .chain(self.entry.env.iter().filter(|env| !env.secret).map(|env| {
                (
                    env.key.clone(),
                    false,
                    env.value.as_deref().is_some_and(provided),
                    self.required(&env.key),
                )
            }))
            .collect()
    }

    pub(crate) fn review_credentials_for(
        &self,
        existing: Option<&ServerEntry>,
    ) -> Result<Vec<(String, bool, bool, bool)>, String> {
        let mut credentials = self.review_credentials();
        if let Some(existing) = existing {
            for (key, secret, present, _) in &mut credentials {
                if *secret && !*present {
                    *present = secrets::get_vault_secret_result(&existing.id, key)
                        .map_err(|_| VAULT_FAILURE)?
                        .as_deref()
                        .is_some_and(provided);
                }
            }
        }
        Ok(credentials)
    }

    /// Missing values entered in review stay in memory until the transaction succeeds.
    pub(crate) fn supply(
        &mut self,
        inputs: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        for (key, value) in inputs {
            if !provided(value) {
                return Err("Enter a credential value before retrying.".into());
            }
            let target = if crate::registry_controller::is_remote_entry(&self.entry)
                && key.eq_ignore_ascii_case("authorization")
                && !header_row(self.entry.unknown_fields.get("headerKeys"), key)
            {
                secrets::HTTP_AUTH_KEY
            } else {
                key
            };
            if let Some((_, saved)) = self.values.iter_mut().find(|(name, _)| name == target) {
                let value = if target == secrets::HTTP_AUTH_KEY {
                    crate::registry_controller::validated_bearer(value)?
                } else {
                    value
                };
                *saved = Some(value.to_string());
            } else if let Some(env) = self
                .entry
                .env
                .iter_mut()
                .find(|env| &env.key == key && !env.secret && env.value.is_none())
            {
                env.value = Some(value.clone());
            } else {
                return Err("Credential is not part of this reviewed server. Review again.".into());
            }
        }
        Ok(())
    }

    pub(crate) fn prepare(
        entry: ServerEntry,
        definition: Option<&serde_json::Value>,
    ) -> Result<Self, String> {
        Self::prepare_with_choices(entry, definition, None)
    }

    pub(crate) fn prepare_with_choices(
        mut entry: ServerEntry,
        definition: Option<&serde_json::Value>,
        choices: Option<&std::collections::BTreeMap<String, bool>>,
    ) -> Result<Self, String> {
        if entry
            .command
            .as_deref()
            .is_some_and(registry::arg_looks_secret)
        {
            return Err("The command contains a credential. Move it to an environment setting and review again. Client config unchanged.".into());
        }
        let bearer_env = definition.and_then(bearer_env);
        if let Some(definition) = definition {
            if entry.source.as_deref() == Some("imported:mistral-vibe") {
                crate::clients::vibe_keep_native(&entry.name, definition)?;
            }
            if entry.source.as_deref() == Some("imported:dcode") {
                if let Some(cwd) = definition.get("cwd") {
                    let cwd = cwd.as_str().filter(|cwd| !cwd.is_empty()).ok_or(
                        "Deep Agents Code server 'cwd' must be a non-empty string. Client config unchanged.",
                    )?;
                    entry.cwd = Some(cwd.to_string());
                }
            }
            for field in ["env", "environment", "envs", "headers", "http_headers"] {
                if let Some(settings) = definition.get(field).and_then(|v| v.as_object()) {
                    for key in settings.keys() {
                        if key.is_empty() || key.contains(['=', '\0']) {
                            return Err("An imported credential has an invalid name. Fix its native config and review again.".into());
                        }
                        if !entry.env.iter().any(|e| &e.key == key) {
                            entry.env.push(registry::EnvVar {
                                key: key.clone(),
                                value: None,
                                secret: true,
                                unknown_fields: Default::default(),
                            });
                        }
                    }
                }
            }
            if let Some(key) = bearer_env {
                if key.contains(['=', '\0']) {
                    return Err("An imported credential has an invalid name. Fix its native config and review again.".into());
                }
                if !entry.env.iter().any(|e| e.key == key) {
                    entry.env.push(registry::EnvVar {
                        key: key.into(),
                        value: None,
                        secret: true,
                        unknown_fields: Default::default(),
                    });
                }
            }
            if entry.source.as_deref() == Some("imported:nullclaw") {
                // NullClaw's McpServerConfig defaults to 10s, Toolport to 30s.
                let ms = match definition.get("timeout_ms") {
                    None => 10_000,
                    Some(value) => value.as_u64().ok_or(
                        "NullClaw timeout_ms must be an integer. Client config unchanged.",
                    )?,
                };
                registry::validate_request_timeout_ms(ms).map_err(|error| {
                    format!(
                        "Cannot import NullClaw server '{}': invalid timeout_ms ({error}). Client config unchanged.",
                        entry.name
                    )
                })?;
                entry.request_timeout_ms = Some(ms);
            }
            if definition
                .get("env_http_headers")
                .and_then(|v| v.as_object())
                .is_some_and(|v| !v.is_empty())
            {
                return Err("This server uses HTTP headers from environment variables. Keep its native entry until those headers are supported.".into());
            }
        }
        let mut skipped_env = Vec::new();
        let remote = crate::registry_controller::is_remote_entry(&entry);
        if remote {
            let headers = entry.unknown_fields.get("headerKeys");
            entry.env.retain(|env| {
                let keep = remote_row_allowed(
                    &env.key,
                    env.unknown_fields.contains_key("source"),
                    headers,
                    bearer_env,
                );
                if !keep && !skipped_env.contains(&env.key) {
                    skipped_env.push(env.key.clone());
                }
                keep
            });
            if let Some(launch) = &mut entry.launch {
                launch.required_env.retain(|key| !skipped_env.contains(key));
            }
        }
        let mut values = Vec::new();
        let mut plain = Vec::new();
        let mut references = Vec::new();
        crate::secret_refs::validate_server(&entry).map_err(|e| e.to_string())?;
        for env in &entry.env {
            if crate::secret_refs::reference_for(env).is_some() {
                references.push(env.clone());
                continue;
            }
            let value = definition
                .and_then(|d| {
                    ["env", "environment", "envs", "headers", "http_headers"]
                        .into_iter()
                        .find_map(|field| d.get(field)?.get(&env.key))
                })
                .and_then(|value| match value {
                    serde_json::Value::String(s) => Some(s.clone()),
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    serde_json::Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                });
            let secret = choices
                .and_then(|c| c.get(&env.key))
                .copied()
                .unwrap_or_else(|| {
                    if definition.is_none() {
                        env.secret
                    } else {
                        secret_env(&env.key, value.as_deref())
                    }
                });
            if secret
                || env.key.eq_ignore_ascii_case("authorization")
                || bearer_env == Some(env.key.as_str())
                || (remote && env.key == secrets::HTTP_AUTH_KEY)
            {
                values.push((env.key.clone(), value));
            } else {
                let mut env = env.clone();
                env.secret = false;
                env.value = value.filter(|v| provided(v));
                plain.push(env);
            }
        }
        if remote {
            // Arbitrary header schemes have no equivalent in Toolport's bearer
            // transport. Refuse the cutover instead of silently dropping them.
            if let Some(definition) = definition {
                for field in ["headers", "http_headers"] {
                    if let Some(headers) = definition.get(field).and_then(|v| v.as_object()) {
                        if headers
                            .keys()
                            .any(|key| !key.eq_ignore_ascii_case("authorization"))
                        {
                            return Err("This server uses custom HTTP headers. Keep its native entry until those headers are supported.".into());
                        }
                    }
                }
            }
            for (key, value) in &mut values {
                if key.eq_ignore_ascii_case("authorization")
                    && !header_row(entry.unknown_fields.get("headerKeys"), key)
                {
                    if let Some(raw) = value {
                        let words = raw.split_whitespace().count();
                        *raw = match crate::registry_controller::bearer_token(raw) {
                            Ok(token) if words == 2 => token.to_string(),
                            Ok(_) | Err(crate::registry_controller::AuthValueError::NoToken) => {
                                return Err("This server needs a bearer token. Review its native authentication settings. Client config unchanged.".into());
                            }
                            Err(crate::registry_controller::AuthValueError::OtherScheme) => {
                                return Err("This server uses unsupported HTTP authentication. Keep its native entry.".into());
                            }
                        };
                    }
                    if let Some(launch) = &mut entry.launch {
                        for required in &mut launch.required_env {
                            if required == key {
                                *required = secrets::HTTP_AUTH_KEY.into();
                            }
                        }
                    }
                    *key = secrets::HTTP_AUTH_KEY.into();
                }
            }
            if let Some(url) = entry.url.as_ref() {
                let secret = url::Url::parse(url).is_ok_and(|parsed| {
                    parsed.query().is_some()
                        || !parsed.username().is_empty()
                        || parsed.password().is_some()
                        || secret_url_path(&parsed)
                });
                if secret {
                    values.push((secrets::IMPORTED_URL_KEY.into(), Some(url.clone())));
                    entry.url = Some(shown_url(url));
                    // Older builds preserve unknown metadata but never use it for auth.
                    entry.unknown_fields.insert(
                        "importedUrlKey".into(),
                        serde_json::json!(secrets::IMPORTED_URL_KEY),
                    );
                }
            }
        }
        if let Some(launch) = &mut entry.launch {
            for input in &mut launch.inputs {
                if input.secret {
                    values.push((input.key.clone(), input.value.take()));
                }
            }
        }
        let mask = registry::secret_arg_mask(&entry.args);
        let had_launch = entry.launch.is_some();
        let mut launch = entry.launch.take().unwrap_or_default();
        for (index, secret) in mask.into_iter().enumerate() {
            if !secret || launch.bindings.iter().any(|binding| binding.index == index) {
                continue;
            }
            let key = imported_arg_key(index);
            values.push((
                key.clone(),
                Some(std::mem::replace(
                    &mut entry.args[index],
                    "<launch-input>".into(),
                )),
            ));
            launch.inputs.push(registry::LaunchInput {
                key: key.clone(),
                label: format!("Imported argument {}", index + 1),
                secret: true,
                required: true,
                value: None,
                unknown_fields: Default::default(),
            });
            launch.bindings.push(registry::ArgBinding {
                index,
                parts: vec![registry::ArgPart::Input {
                    key,
                    unknown_fields: Default::default(),
                }],
                unknown_fields: Default::default(),
            });
        }
        entry.env = values
            .iter()
            .filter(|(key, _)| {
                key != secrets::IMPORTED_URL_KEY && !launch.inputs.iter().any(|i| &i.key == key)
            })
            .map(|(key, _)| registry::EnvVar {
                key: key.clone(),
                value: None,
                secret: true,
                unknown_fields: Default::default(),
            })
            .collect();
        entry.env.extend(plain);
        entry.env.extend(references);
        if !had_launch {
            launch.required_env = entry.env.iter().map(|e| e.key.clone()).collect();
        }
        if had_launch || !launch.inputs.is_empty() || !launch.required_env.is_empty() {
            entry.launch = Some(launch);
        }
        Ok(Self {
            entry,
            values,
            skipped_env,
        })
    }

    pub(crate) fn updates(&self, existing: &ServerEntry) -> Vec<String> {
        let mut fields = Vec::new();
        for (label, left, right) in [
            (
                "Environment",
                serde_json::to_value(&existing.env).unwrap(),
                serde_json::to_value(&self.entry.env).unwrap(),
            ),
            (
                "Launch settings",
                serde_json::to_value(&existing.launch).unwrap(),
                serde_json::to_value(&self.entry.launch).unwrap(),
            ),
            (
                "Arguments",
                serde_json::to_value(&existing.args).unwrap(),
                serde_json::to_value(&self.entry.args).unwrap(),
            ),
            (
                "URL",
                serde_json::to_value(&existing.url).unwrap(),
                serde_json::to_value(&self.entry.url).unwrap(),
            ),
        ] {
            if left != right {
                fields.push(label.into());
            }
        }
        if self.values.iter().any(|(key, value)| {
            value.as_deref().is_some_and(provided)
                && secrets::get_vault_secret_result(&existing.id, key)
                    .ok()
                    .flatten()
                    != *value
        }) {
            fields.push("Credentials".into());
        }
        fields
    }

    pub(crate) fn matches(&self, existing: &ServerEntry) -> Result<bool, String> {
        if existing.command != self.entry.command || existing.transport != self.entry.transport {
            return Ok(false);
        }
        // A read that failed (a locked keyring) is reported as such, not as the
        // missing value `resolve_args_with` would name.
        let read_failed = std::cell::Cell::new(false);
        let args = |server: &ServerEntry, imported: bool| {
            crate::launch_inputs::resolve_args_with(server, |id, key| {
                if imported {
                    if let Some((_, value)) = self.values.iter().find(|(name, _)| name == key) {
                        return Ok(value.clone());
                    }
                }
                secrets::get_vault_secret_result(id, key).inspect_err(|_| read_failed.set(true))
            })
            .map(|args| args.args)
            .map_err(|error| {
                if read_failed.get() {
                    VAULT_FAILURE.to_string()
                } else {
                    error
                }
            })
        };
        if args(existing, false)? != args(&self.entry, true)? {
            return Ok(false);
        }
        let existing_url = if has_imported_url(existing) {
            // The registry holds only the redacted display URL; comparing that would
            // claim (or deny) identity on a URL that is not the real endpoint.
            let url = secrets::get_vault_secret_result(&existing.id, secrets::IMPORTED_URL_KEY)
                .map_err(|_| VAULT_FAILURE)?
                .filter(|url| url::Url::parse(url).is_ok())
                .ok_or_else(|| {
                    format!(
                        "The saved address of {} is missing from the keychain. Enter its URL again under Servers.",
                        existing.name
                    )
                })?;
            Some(url)
        } else {
            existing.url.clone()
        };
        let imported_url = self
            .values
            .iter()
            .find(|(key, _)| key == secrets::IMPORTED_URL_KEY)
            .and_then(|(_, value)| value.clone())
            .or(self.entry.url.clone());
        Ok(existing_url == imported_url)
    }

    pub(crate) fn transfer_into(
        &self,
        id: &str,
        writes: &mut VaultWrites,
        existing: bool,
    ) -> Result<Vec<String>, String> {
        self.transfer_with(
            id,
            existing,
            secrets::get_vault_secret_result,
            |id, key, value| writes.write(id, key, value),
        )
    }

    fn transfer_with(
        &self,
        id: &str,
        existing: bool,
        mut read: impl FnMut(&str, &str) -> Result<Option<String>, String>,
        mut write: impl FnMut(&str, &str, &str) -> Result<(), String>,
    ) -> Result<Vec<String>, String> {
        let mut missing = Vec::new();
        for (key, imported) in &self.values {
            let current = read(id, key).map_err(|_| VAULT_FAILURE.to_string())?;
            let Some(value) = imported.as_deref().filter(|v| provided(v)) else {
                let required = self.entry.launch.as_ref().is_none_or(|launch| {
                    launch
                        .inputs
                        .iter()
                        .find(|input| &input.key == key)
                        .map(|input| input.required)
                        .unwrap_or_else(|| launch.required_env.contains(key))
                });
                if required && (!existing || current.is_none_or(|v| !provided(&v))) {
                    missing.push(key.clone());
                }
                continue;
            };
            if existing && current.as_deref() == Some(value) {
                continue;
            }
            write(id, key, value).map_err(|_| VAULT_FAILURE.to_string())?;
            if read(id, key)
                .map_err(|_| VAULT_FAILURE.to_string())?
                .as_deref()
                != Some(value)
            {
                return Err(VAULT_FAILURE.into());
            }
        }
        for env in self.entry.env.iter().filter(|env| !env.secret) {
            if env.value.as_deref().is_none_or(|value| !provided(value))
                && self
                    .entry
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.required_env.contains(&env.key))
            {
                missing.push(env.key.clone());
            }
        }
        Ok(missing)
    }
}

pub(crate) fn has_secrets(server: &ServerEntry) -> bool {
    has_imported_url(server)
        || server.env.iter().any(|env| env.secret)
        || server
            .launch
            .as_ref()
            .is_some_and(|launch| launch.inputs.iter().any(|input| input.secret))
}

pub(crate) fn has_imported_url(server: &ServerEntry) -> bool {
    server
        .unknown_fields
        .get("importedUrlKey")
        .and_then(|value| value.as_str())
        == Some(secrets::IMPORTED_URL_KEY)
        || server
            .env
            .iter()
            .any(|env| env.key == secrets::IMPORTED_URL_KEY)
}

pub(crate) fn ready(server: &ServerEntry) -> Result<bool, String> {
    if has_imported_url(server)
        && secrets::get_vault_secret_result(&server.id, secrets::IMPORTED_URL_KEY)
            .map_err(|_| VAULT_FAILURE.to_string())?
            .is_none_or(|value| !provided(&value))
    {
        return Ok(false);
    }
    for env in &server.env {
        if !env.secret
            && env.value.as_deref().is_none_or(|value| !provided(value))
            && server
                .launch
                .as_ref()
                .is_some_and(|launch| launch.required_env.contains(&env.key))
        {
            return Ok(false);
        }
        if env.secret
            && env.value.is_none()
            && server
                .launch
                .as_ref()
                .is_none_or(|launch| launch.required_env.contains(&env.key))
        {
            let value = secrets::get_vault_secret_result(&server.id, &env.key)
                .map_err(|_| VAULT_FAILURE.to_string())?;
            if value.is_none_or(|value| !provided(&value)) {
                return Ok(false);
            }
        }
    }
    if let Some(launch) = &server.launch {
        for input in launch.inputs.iter().filter(|i| i.secret && i.required) {
            if secrets::get_vault_secret_result(&server.id, &input.key)
                .map_err(|_| VAULT_FAILURE.to_string())?
                .is_none_or(|value| !provided(&value))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The stored name of a secret launch argument at `index`, as an import names
/// it. Redaction uses the same name for that argument's value.
pub(crate) fn imported_arg_key(index: usize) -> String {
    format!("IMPORTED_ARG_{index}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(remote: bool) -> ServerEntry {
        serde_json::from_value(json!({"id":"imported","name":"Synthetic","transport":if remote {"http"} else {"stdio"},"command":if remote {None} else {Some("mock")},"args":[],"url":if remote {Some("https://example.invalid/mcp?token=synthetic-url-secret")} else {None},"env":[{"key":if remote {"Authorization"} else {"PAT"},"secret":true}]})).unwrap()
    }

    #[test]
    fn imported_bearer_variable_rejects_invalid_names() {
        for name in ["TOKEN=OTHER", "TOKEN\0OTHER"] {
            let result = Import::prepare(entry(true), Some(&json!({"bearerTokenEnvVar":name})));
            let Err(error) = result else {
                panic!("an invalid bearer variable name was accepted");
            };
            assert_eq!(
                error,
                "An imported credential has an invalid name. Fix its native config and review again."
            );
        }
    }

    #[test]
    fn nanobot_imports_only_the_active_transports_credentials() {
        let root =
            std::env::temp_dir().join(format!("toolport-nanobot-import-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        for (kind, remote) in [("sse", true), ("streamableHttp", true), ("stdio", false)] {
            let mut raw = json!({"type":kind,"command":"node","args":["old.js"],"url":"https://example.invalid/mcp","env":{"Authorization":"Bearer stdio-secret","STDIO_ONLY":"ignored"},"headers":{"Authorization":"Bearer remote-secret"},"environment":{"UNKNOWN_ONLY":"ignored"},"bearerTokenEnvVar":"UNKNOWN_TOKEN","requestInit":{"headers":{"PHANTOM_ONLY":"ignored"}}});
            if !remote {
                raw["headers"]["REMOTE_ONLY"] = "ignored".into();
            }
            std::fs::write(
                &path,
                json!({"tools":{"mcpServers":{"native":raw}}}).to_string(),
            )
            .unwrap();
            let client = crate::clients::DetectedClient {
                id: "nanobot".into(),
                name: "nanobot".into(),
                uses_connectors: false,
                location_removable: false,
                location_kept_by_t3_code: false,
                discovery: crate::clients::DiscoveryCapabilities {
                    auto_mode: "lazy",
                    native_tool_search: Some(false),
                    tools_list_changed: Some(false),
                    cold_full_list_wait_ms: 5000,
                    max_tools: None,
                    auto_full_max_tools: None,
                    evidence: "test",
                },
                config_path: path.display().to_string(),
                config_exists: true,
                app_present: true,
                servers: vec![],
                plugin_servers: vec![],
                gateway_installed: false,
                entry_state: crate::clients::GatewayEntryState::Absent,
                error: None,
                claude_profile: None,
                t3_code: Vec::new(),
                shared: None,
            };
            let definition = crate::clients::import_definition(&client, "native")
                .unwrap()
                .unwrap();
            let mut server = entry(remote);
            server.url = remote.then(|| "https://example.invalid/mcp".into());
            server.env.clear();
            let import = Import::prepare(server, Some(&definition)).unwrap();
            assert!(!import.entry.env.iter().any(|env| matches!(
                env.key.as_str(),
                "UNKNOWN_ONLY" | "UNKNOWN_TOKEN" | "PHANTOM_ONLY"
            )));
            let actual = import
                .values
                .iter()
                .find(|(key, _)| {
                    key == if remote {
                        secrets::HTTP_AUTH_KEY
                    } else {
                        "Authorization"
                    }
                })
                .unwrap()
                .1
                .as_deref();
            assert_eq!(
                actual,
                Some(if remote {
                    "remote-secret"
                } else {
                    "Bearer stdio-secret"
                }),
                "{kind}"
            );
            assert!(!import
                .entry
                .env
                .iter()
                .any(|env| env.key == if remote { "STDIO_ONLY" } else { "REMOTE_ONLY" }));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reviewed_secret_heuristics_cover_connection_strings_and_word_names() {
        for (key, value) in [
            ("DATABASE_URL", "postgres://u:p@host/db"),
            ("CACHE", "redis://:pw@h:6379"),
            (
                "CONNECTION",
                "Server=h; Password = private value; Database=d",
            ),
            ("CONNECTION", "Server=h;Pwd=secret"),
            ("ENDPOINT", "https://host/mcp?v=1"),
            ("VALUE", "0123456789abcdef0123456789abcdef"),
            ("API_KEY", "small"),
            ("APIKEY", "x"),
            ("apiKey", "x"),
            ("accessToken", "x"),
            ("GPG_PASSPHRASE", "x"),
            ("DB_PASSWD", "x"),
            ("API_KEYS", "x"),
            ("CLIENTSECRET", "x"),
            ("PAT", "small"),
        ] {
            assert!(secret_env(key, Some(value)), "{key} was left plain");
        }
        for key in [
            "PATH",
            "MONKEY",
            "KEYBOARD",
            "COMPASS",
            "COMPATIBILITY",
            "PATTERN",
            "PORT",
        ] {
            assert!(
                !secret_env(key, Some("/usr/bin")),
                "{key} was falsely vaulted"
            );
        }
    }

    #[test]
    fn switch_and_flag_values_are_not_vaulted_by_name() {
        for (key, value) in [
            ("NODE_TLS_REJECT_UNAUTHORIZED", "0"),
            ("TOKENIZERS_PARALLELISM", "false"),
            ("TOKENIZERS_PARALLELISM", "2"),
            ("AUTH_ENABLED", "true"),
            ("AUTH_REQUIRED", "yes"),
            ("API_KEY", "off"),
            ("AUTH_METHOD", "oauth"),
            ("TOKEN_TYPE", "bearer"),
            ("KEY_FILE", "/home/me/key.pem"),
            ("TOKEN_TTL", "3600"),
            ("API_KEY_ID", "key-slot-1"),
            // Multi-byte UTF-8 under a non-secret qualifier must never panic on prefix slicing.
            ("GIT_AUTHOR_NAME", "山田太郎"),
        ] {
            assert!(!secret_env(key, Some(value)), "{key}={value} was vaulted");
        }
        for (key, value) in [
            ("API_KEY", "small"),
            ("AUTH_TOKEN", "abc"),
            ("PASSWORD", "hunter2"),
            ("DB_PASSWORD_PROD", "hunter2pass"),
            ("API_KEY_DEV", "mysecret"),
            ("API_KEY_1", "small"),
            ("SMTP_PASSWORD_2", "correcthorsebatterystaple"),
            ("GITHUB_TOKEN", "ghp_0123456789abcdefghij"),
            ("AUTH_FILE", " ghp_0123456789abcdefghij "),
            ("AUTH_HEADER", "Bearer opaque"),
            ("TOKEN_VALUE", "a1b2c3d4e5f6g7h8i9j0"),
            ("AUTH_URL", "https://user:pw@host/x"),
            ("OPENAI", "sk-proj-0123456789"),
            ("API_KEY", ""),
            ("API_KEY", "${API_KEY}"),
            // A credential still to be filled in, even under a qualifying name.
            ("AUTH_HEADER", ""),
            ("TOKEN_VALUE", "${TOKEN_VALUE}"),
        ] {
            assert!(secret_env(key, Some(value)), "{key}={value} was left plain");
        }
        // Name-only checks still flag the name.
        assert!(secret_env("AUTH_ENABLED", None));
    }

    #[test]
    fn reviewed_bearer_env_names_always_remain_secret() {
        for key in ["LINEAR_APIKEY", "MCP_CRED"] {
            let mut raw = entry(true);
            raw.env.clear();
            raw.url = Some("https://example.invalid/mcp".into());
            let import = Import::prepare_with_choices(
                raw,
                Some(&json!({"bearerTokenEnvVar":key})),
                Some(&std::collections::BTreeMap::from([(key.into(), false)])),
            )
            .unwrap();
            assert!(
                import
                    .entry
                    .env
                    .iter()
                    .find(|env| env.key == key)
                    .unwrap()
                    .secret
            );
            assert!(import
                .review_credentials()
                .iter()
                .any(|env| env.0 == key && env.1));
        }
    }

    #[test]
    fn reviewed_optional_launch_input_stays_optional() {
        let mut raw = entry(false);
        raw.launch = Some(
            serde_json::from_value(json!({"inputs":[],"bindings":[],"requiredEnv":[]})).unwrap(),
        );
        let import = Import::prepare(raw, Some(&json!({"env":{"PAT":"${PAT}"}}))).unwrap();
        let credentials = import.review_credentials();
        assert_eq!(credentials, vec![("PAT".into(), true, false, false)]);
    }

    #[test]
    fn reviewed_environment_matching_does_not_widen_endpoint_paths() {
        for path in ["/author/mcp", "/tokenizer/mcp", "/monkey/mcp"] {
            assert!(
                !secret_url_path(
                    &url::Url::parse(&format!("https://example.invalid{path}")).unwrap()
                ),
                "harmless path widened: {path}"
            );
        }
        for path in ["/oauth/token/mcp", "/auth/mcp", "/sk-private-path"] {
            assert!(
                secret_url_path(
                    &url::Url::parse(&format!("https://example.invalid{path}")).unwrap()
                ),
                "existing path protection lost: {path}"
            );
        }
    }

    #[test]
    fn reviewed_path_only_endpoint_is_vaulted_and_masked() {
        let mut raw = entry(true);
        raw.env.clear();
        raw.url = Some("https://example.invalid/sk-private-path".into());
        let import = Import::prepare(raw, None).unwrap();
        assert_eq!(
            import.entry.url.as_deref(),
            Some("https://example.invalid/")
        );
        assert!(import
            .values
            .iter()
            .any(|(key, _)| key == secrets::IMPORTED_URL_KEY));
        assert!(!serde_json::to_string(&import.entry)
            .unwrap()
            .contains("sk-private-path"));
    }

    #[test]
    fn agent_inception_capability_urls_are_vaulted_even_with_low_entropy() {
        for secret_url in [
            "https://agent-inception.com/mcp/aaaaaaaaaaaaaaaabbbb",
            "http://agent-inception.com/mcp/world-code-1234",
            "https://agent-inception.com/./mcp/aaaaaaaaaaaaaaaabbbb",
            "https://WWW.AGENT-INCEPTION.COM./MCP/abc",
        ] {
            assert!(
                secret_url_path(&url::Url::parse(secret_url).unwrap()),
                "expected capability URL to be treated as secret: {secret_url}"
            );
        }
        for public_or_other in [
            "https://agent-inception.com/mcp",
            "https://agent-inception.com/mcp/",
            "http://localhost:5173/mcp",
            "file:///mcp/world-code-1234",
            "file://agent-inception.com/mcp/abc",
            "https://agent-inception.com.evil.dev/mcp/world-code-1234",
            "https://evilagent-inception.com/mcp/world-code-1234",
        ] {
            assert!(
                !secret_url_path(&url::Url::parse(public_or_other).unwrap()),
                "expected URL not to trigger capability path vaulting: {public_or_other}"
            );
        }

        let mut raw = entry(true);
        raw.env.clear();
        raw.url = Some("https://agent-inception.com/mcp/aaaaaaaaaaaaaaaabbbb".into());
        let import = Import::prepare(raw, None).unwrap();
        assert_eq!(
            import.entry.url.as_deref(),
            Some("https://agent-inception.com/")
        );
        assert_eq!(
            import
                .entry
                .unknown_fields
                .get("importedUrlKey")
                .and_then(|v| v.as_str()),
            Some(secrets::IMPORTED_URL_KEY)
        );
        assert!(import.values.iter().any(|(key, value)| {
            key == secrets::IMPORTED_URL_KEY
                && value.as_deref() == Some("https://agent-inception.com/mcp/aaaaaaaaaaaaaaaabbbb")
        }));
        assert!(!serde_json::to_string(&import.entry)
            .unwrap()
            .contains("aaaaaaaaaaaaaaaabbbb"));
    }

    #[test]
    fn reviewed_url_reference_is_ignored_by_legacy_bearer_selection() {
        let import = Import::prepare(entry(true), None).unwrap();
        // v1.24.0 remote.rs:955-964 only examines secret env entries with no value.
        assert!(!import
            .entry
            .env
            .iter()
            .any(|e| e.secret && e.value.is_none() && e.key == secrets::IMPORTED_URL_KEY));
    }

    #[test]
    fn exact_placeholders_do_not_reject_real_secret_prefixes() {
        for value in ["$actual-secret", "{real-secret}", "<actual-secret>"] {
            assert!(provided(value), "{value}");
        }
        for value in ["${TOKEN}", "<your-key>", ""] {
            assert!(!provided(value), "{value}");
        }
    }

    #[test]
    fn ordinary_environment_values_stay_plain() {
        let import = Import::prepare(
            entry(false),
            Some(&json!({"env":{"PAT":"synthetic-pat-secret","PORT":3000}})),
        )
        .unwrap();
        let port = import
            .entry
            .env
            .iter()
            .find(|env| env.key == "PORT")
            .unwrap();
        assert!(!port.secret);
        assert_eq!(port.value.as_deref(), Some("3000"));
    }

    #[test]
    fn ordinary_missing_environment_values_stay_off_until_supplied() {
        let mut import = Import::prepare(
            entry(false),
            Some(&json!({"env":{"PAT":"synthetic-pat","PORT":"${PORT}"}})),
        )
        .unwrap();
        let vault = std::cell::RefCell::new(std::collections::HashMap::new());
        let missing = import
            .transfer_with(
                "imported",
                true,
                |_, key| Ok(vault.borrow().get(key).cloned()),
                |_, key, value| {
                    vault
                        .borrow_mut()
                        .insert(key.to_string(), value.to_string());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(missing, ["PORT"]);
        import
            .supply(&std::collections::BTreeMap::from([(
                "PORT".into(),
                "3000".into(),
            )]))
            .unwrap();
        assert_eq!(
            import
                .entry
                .env
                .iter()
                .find(|env| env.key == "PORT")
                .unwrap()
                .value
                .as_deref(),
            Some("3000")
        );
        assert!(!vault.borrow().contains_key("PORT"));
    }

    #[test]
    fn reviewed_values_are_references_and_transfer_once() {
        let mut raw = entry(false);
        raw.args = vec!["--token".into(), "synthetic-argument-secret".into()];
        let import =
            Import::prepare(raw, Some(&json!({"env":{"PAT":"synthetic-pat-secret"}}))).unwrap();
        let serialized = serde_json::to_string(&import.entry).unwrap();
        for secret in ["synthetic-pat-secret", "synthetic-argument-secret"] {
            assert!(!serialized.contains(secret));
        }
        assert_eq!(import.entry.args[1], "<launch-input>");
        let vault = std::cell::RefCell::new(std::collections::HashMap::new());
        let writes = std::cell::Cell::new(0);
        for _ in 0..2 {
            assert!(import
                .transfer_with(
                    "imported",
                    true,
                    |_, key| Ok(vault.borrow().get(key).cloned()),
                    |_, key, value| {
                        writes.set(writes.get() + 1);
                        vault
                            .borrow_mut()
                            .insert(key.to_string(), value.to_string());
                        Ok(())
                    }
                )
                .unwrap()
                .is_empty());
        }
        assert_eq!(writes.get(), 2);
    }

    #[test]
    fn existing_launch_bindings_and_optional_env_remain_usable() {
        let mut server = entry(false);
        server.args = vec!["--token".into(), "<launch-input>".into()];
        server.env[0].key = "OPTIONAL".into();
        server.launch = Some(serde_json::from_value(json!({
            "inputs":[{"key":"TOKEN","label":"Token","secret":true,"required":true,"value":"synthetic-launch-secret"}],
            "bindings":[{"index":1,"parts":[{"kind":"input","key":"TOKEN"}]}],"requiredEnv":[]
        })).unwrap());
        let import = Import::prepare(server, None).unwrap();
        let vault = std::cell::RefCell::new(std::collections::HashMap::new());
        assert!(import
            .transfer_with(
                "imported",
                true,
                |_, key| Ok(vault.borrow().get(key).cloned()),
                |_, key, value| {
                    vault
                        .borrow_mut()
                        .insert(key.to_string(), value.to_string());
                    Ok(())
                }
            )
            .unwrap()
            .is_empty());
        let resolved = crate::launch_inputs::resolve_args_with(&import.entry, |_, key| {
            Ok(vault.borrow().get(key).cloned())
        })
        .unwrap();
        assert_eq!(resolved.args, ["--token", "synthetic-launch-secret"]);
        assert_eq!(import.entry.launch.as_ref().unwrap().bindings.len(), 1);
        assert!(!serde_json::to_string(&import.entry)
            .unwrap()
            .contains("synthetic-launch-secret"));
    }

    #[test]
    fn remote_pat_and_url_are_vaulted_without_double_bearer() {
        let import = Import::prepare(
            entry(true),
            Some(&json!({"headers":{"Authorization":"Bearer synthetic-pat-secret"}})),
        )
        .unwrap();
        assert_eq!(
            import.entry.url.as_deref(),
            Some("https://example.invalid/mcp")
        );
        let serialized = serde_json::to_string(&import.entry).unwrap();
        assert!(!serialized.contains("synthetic"));
        assert!(import.values.contains(&(
            secrets::HTTP_AUTH_KEY.into(),
            Some("synthetic-pat-secret".into())
        )));
        assert!(import
            .values
            .iter()
            .any(|(key, value)| key == secrets::IMPORTED_URL_KEY
                && value.as_ref().unwrap().contains("synthetic-url-secret")));
    }

    #[test]
    fn missing_input_and_vault_failure_are_distinct_and_opaque() {
        let missing =
            Import::prepare(entry(false), Some(&json!({"env":{"PAT":"${PAT}"}}))).unwrap();
        assert_eq!(
            missing
                .transfer_with(
                    "imported",
                    true,
                    |_, _| Ok(None),
                    |_, _, _| panic!("placeholder is not a credential")
                )
                .unwrap(),
            ["PAT"]
        );
        let import = Import::prepare(
            entry(false),
            Some(&json!({"env":{"PAT":"synthetic-pat-secret"}})),
        )
        .unwrap();
        let error = import
            .transfer_with(
                "imported",
                true,
                |_, _| Ok(None),
                |_, _, _| Err("provider echoed synthetic-pat-secret".into()),
            )
            .unwrap_err();
        assert_eq!(error, VAULT_FAILURE);
        assert!(!error.contains("synthetic-pat-secret"));
        assert_eq!(
            import
                .transfer_with(
                    "imported",
                    true,
                    |_, _| Err("private provider error".into()),
                    |_, _, _| panic!("read failed")
                )
                .unwrap_err(),
            VAULT_FAILURE
        );
    }

    #[test]
    fn detected_serialization_masks_url_and_arguments() {
        let server = crate::clients::McpServer {
            name: "Synthetic".into(),
            transport: "http".into(),
            command: None,
            args: vec!["--token=synthetic-argument-secret".into()],
            url: Some(
                "https://user:synthetic-password@example.invalid/mcp?token=synthetic-url-secret"
                    .into(),
            ),
            env_keys: vec!["PAT".into()],
        };
        let ui = serde_json::to_string(&server).unwrap();
        assert!(!ui.contains("synthetic"));
        assert!(ui.contains("<launch-input>"));
    }

    #[test]
    fn unsupported_headers_are_refused_before_transfer() {
        assert!(Import::prepare(
            entry(true),
            Some(&json!({"headers":{"X-API-Key":"synthetic-pat-secret"}}))
        )
        .err()
        .unwrap()
        .contains("custom HTTP headers"));
    }
}
