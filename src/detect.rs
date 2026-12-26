//! Which account or route the Claude processes of a running Obsidian use. Pure logic: it gets
//! environment variables, settings JSON and the answer of `claude auth status`, and keeps only
//! yes/no traits, never a key or token value.
//!
//! "Max" tells the user that nothing is billed on top, so it is only reported when everything
//! points to it. Anything unclear is [`Detected::Unknown`].

use serde_json::Value;

use crate::freellm::{LocalUrl, parse_local_url};

/// Ordered by how much a wrong guess in the other direction would cost: the highest wins when
/// several processes differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Detected {
    Max,
    FreeLlm,
    /// It could not be checked (no CLI, no access, unclear answer). Never shown as Max or FreeLLM,
    /// but it does not question a start by this app either.
    Unverified,
    /// Something shows that the requests go elsewhere (other address, token, cloud provider).
    Unknown,
    ApiKey,
}

/// What the variables and settings of one process say about where its requests go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Traits {
    pub api_key: bool,
    pub auth_token: bool,
    /// `CLAUDE_CODE_OAUTH_TOKEN`: some account, but `auth status` cannot say which.
    pub oauth_token: bool,
    pub freellm_url: bool,
    pub other_url: bool,
    /// The official address, set explicitly. It matters only next to the FreeLLM one.
    pub anthropic_url: bool,
    /// A cloud provider, another sign-in mechanism, or settings that cannot be judged.
    pub other: bool,
}

impl Traits {
    pub fn merge(self, b: Traits) -> Traits {
        Traits {
            api_key: self.api_key || b.api_key,
            auth_token: self.auth_token || b.auth_token,
            oauth_token: self.oauth_token || b.oauth_token,
            freellm_url: self.freellm_url || b.freellm_url,
            other_url: self.other_url || b.other_url,
            anthropic_url: self.anthropic_url || b.anthropic_url,
            other: self.other || b.other,
        }
    }

    /// Takes one variable into account. Empty values count as not set.
    pub fn add(&mut self, name: &str, value: &str, freellm: &LocalUrl) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let name = name.to_ascii_uppercase();
        match name.as_str() {
            "ANTHROPIC_API_KEY" => self.api_key = true,
            "ANTHROPIC_AUTH_TOKEN" => self.auth_token = true,
            "CLAUDE_CODE_OAUTH_TOKEN" => self.oauth_token = true,
            "ANTHROPIC_BASE_URL" => {
                if parse_local_url(value).is_ok_and(|u| u.to_base_url() == freellm.to_base_url()) {
                    self.freellm_url = true;
                } else if is_anthropic_url(value) {
                    self.anthropic_url = true;
                } else {
                    self.other_url = true;
                }
            }
            // Other ways to sign in or to reach a model, as named in Claude Code itself.
            "ANTHROPIC_PROFILE"
            | "ANTHROPIC_FEDERATION_RULE_ID"
            | "ANTHROPIC_IDENTITY_TOKEN"
            | "ANTHROPIC_IDENTITY_TOKEN_FILE"
            | "ANTHROPIC_UNIX_SOCKET"
            | "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR"
            | "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"
            | "CLAUDE_CODE_HOST_CREDS_FILE"
            | "CLAUDE_SECURESTORAGE_CONFIG_DIR"
            | "ANTHROPIC_CONFIG_DIR"
            | "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR"
            | "CLAUDE_CODE_MANAGED_SETTINGS_PATH"
            | "CLAUDE_CODE_REMOTE_SETTINGS_PATH" => self.other = true,
            // Every `CLAUDE_CODE_USE_*` switches the provider, except the two that only switch a tool.
            n if n.starts_with("CLAUDE_CODE_USE_")
                && !matches!(n, "CLAUDE_CODE_USE_POWERSHELL_TOOL" | "CLAUDE_CODE_USE_COWORK_PLUGINS") =>
            {
                self.other |= !matches!(value, "0" | "false");
            }
            _ => {}
        }
    }

    /// `None` when nothing points away from the signed-in account. FreeLLM (free of charge) is only
    /// claimed when nothing contradicts it.
    pub fn route(self) -> Option<Detected> {
        if self.other_url || self.other || (self.freellm_url && self.anthropic_url) {
            return Some(Detected::Unknown);
        }
        if self.api_key {
            return Some(Detected::ApiKey);
        }
        if self.freellm_url {
            return Some(Detected::FreeLlm);
        }
        (self.auth_token || self.oauth_token).then_some(Detected::Unknown)
    }
}

fn is_anthropic_url(url: &str) -> bool {
    matches!(url.trim_end_matches('/'), "https://api.anthropic.com")
}

/// Traits of a Claude Code settings file (`env`, `apiKeyHelper`). A file that is not a JSON object
/// cannot be judged.
pub fn traits_from_settings(json: &str, freellm: &LocalUrl) -> Traits {
    let mut traits = Traits::default();
    let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(json.trim_start_matches('\u{feff}')) else {
        traits.other = true;
        return traits;
    };
    if settings.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty()) {
        traits.api_key = true;
    }
    if let Some(Value::Object(env)) = settings.get("env") {
        for (name, value) in env {
            traits.add(name, value.as_str().unwrap_or("1"), freellm);
        }
    }
    traits
}

/// Traits of the environment texts in Claudian's settings (`KEY=value` lines), used while no
/// Claude process runs yet.
pub fn traits_from_claudian(json: &str, freellm: &LocalUrl) -> Traits {
    let mut traits = Traits::default();
    let Ok(value) = serde_json::from_str::<Value>(json.trim_start_matches('\u{feff}')) else {
        traits.other = true;
        return traits;
    };
    let texts = [
        value.get("sharedEnvironmentVariables"),
        value.pointer("/providerConfigs/claude/environmentVariables"),
    ];
    for text in texts.into_iter().flatten().filter_map(Value::as_str) {
        for line in text.lines() {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            if let Some((name, value)) = line.split_once('=') {
                let (name, value) = (name.trim(), value.trim().trim_matches(['"', '\'']));
                // Another config folder holds another sign-in, which is not the one asked about.
                traits.other |= name.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") && !value.is_empty();
                traits.add(name, value, freellm);
            }
        }
    }
    traits
}

/// The `authMethod` of a subscription sign-in. In two parts so the language-key test does not take
/// it for a text key.
const SUBSCRIPTION_SIGN_IN: &str = concat!("claude", ".ai");

/// The account `claude auth status` reports. Only the sign-in fields are read; the answer also
/// holds the e-mail address and the organisation, which are never looked at.
pub fn account_from_auth_status(json: &str) -> Detected {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return Detected::Unverified;
    };
    let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
    if value.get("loggedIn").and_then(Value::as_bool) != Some(true) {
        return Detected::Unverified;
    }
    if text("apiProvider") != "firstParty" {
        return Detected::Unknown;
    }
    if !text("apiKeySource").is_empty() || matches!(text("authMethod"), "api_key" | "api_key_helper" | "console") {
        return Detected::ApiKey;
    }
    // Other plans (for example Enterprise) can be billed by use.
    if text("authMethod") == SUBSCRIPTION_SIGN_IN && matches!(text("subscriptionType"), "max" | "pro" | "team") {
        return Detected::Max;
    }
    Detected::Unverified
}

/// The kind of subscription behind a "Max" answer of the detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Pro,
    Max,
    Team,
}

impl Plan {
    const ALL: [Plan; 3] = [Plan::Pro, Plan::Max, Plan::Team];

    /// The product name, the same in every language.
    pub fn name(self) -> &'static str {
        match self {
            Plan::Pro => "Pro",
            Plan::Max => "Max",
            Plan::Team => "Team",
        }
    }

    pub fn from_name(name: &str) -> Option<Plan> {
        Plan::ALL.into_iter().find(|plan| plan.name() == name)
    }
}

/// The plan `claude auth status` reports, only for an answer that counts as a subscription.
pub fn plan_from_auth_status(json: &str) -> Option<Plan> {
    if account_from_auth_status(json) != Detected::Max {
        return None;
    }
    let value = serde_json::from_str::<Value>(json).ok()?;
    let kind = value.get("subscriptionType")?.as_str()?;
    Plan::ALL.into_iter().find(|plan| plan.name().eq_ignore_ascii_case(kind))
}

/// The result over several processes: the most expensive one, and whether they differed.
pub fn combine(results: impl IntoIterator<Item = Detected>) -> Option<(Detected, bool)> {
    let mut all = results.into_iter();
    let first = all.next()?;
    Some(all.fold((first, false), |(worst, mixed), d| (worst.max(d), mixed || d != worst)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_is_read_only_for_a_subscription_sign_in() {
        let answer = |p: &str| {
            format!(r#"{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"{p}"}}"#)
        };
        assert_eq!(plan_from_auth_status(&answer("pro")), Some(Plan::Pro));
        assert_eq!(plan_from_auth_status(&answer("max")), Some(Plan::Max));
        assert_eq!(plan_from_auth_status(&answer("team")), Some(Plan::Team));
        assert_eq!(plan_from_auth_status(&answer("enterprise")), None);
        let key = r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","subscriptionType":"max"}"#;
        assert_eq!(plan_from_auth_status(key), None);
    }

    #[test]
    fn plan_names_round_trip() {
        for plan in [Plan::Pro, Plan::Max, Plan::Team] {
            assert_eq!(Plan::from_name(plan.name()), Some(plan));
        }
        assert_eq!(Plan::from_name("Ultra"), None);
    }

    const KEY: &str = "sk-ant-api03-placeholder";

    fn freellm() -> LocalUrl {
        parse_local_url("http://127.0.0.1:31415").unwrap()
    }

    fn route(vars: &[(&str, &str)]) -> Option<Detected> {
        let mut t = Traits::default();
        for (n, v) in vars {
            t.add(n, v, &freellm());
        }
        t.route()
    }

    #[test]
    fn no_routing_variable_leaves_the_account_to_the_cli() {
        assert_eq!(route(&[("PATH", "x"), ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts")]), None);
        assert_eq!(route(&[("ANTHROPIC_API_KEY", "  ")]), None);
        assert_eq!(route(&[("ANTHROPIC_BASE_URL", "https://api.anthropic.com/")]), None);
        assert_eq!(route(&[("CLAUDE_CODE_USE_BEDROCK", "0")]), None);
    }

    #[test]
    fn a_key_means_api_key_whatever_the_case_of_the_name() {
        assert_eq!(route(&[("ANTHROPIC_API_KEY", KEY)]), Some(Detected::ApiKey));
        assert_eq!(route(&[("Anthropic_Api_Key", KEY)]), Some(Detected::ApiKey));
    }

    #[test]
    fn the_freellm_address_means_freellm() {
        let vars = [("ANTHROPIC_BASE_URL", "http://127.0.0.1:31415/"), ("ANTHROPIC_AUTH_TOKEN", "t")];
        assert_eq!(route(&vars), Some(Detected::FreeLlm));
    }

    #[test]
    fn other_addresses_tokens_and_clouds_are_unknown() {
        assert_eq!(route(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:9999")]), Some(Detected::Unknown));
        let proxy = [("ANTHROPIC_BASE_URL", "https://proxy.example.com"), ("ANTHROPIC_API_KEY", KEY)];
        assert_eq!(route(&proxy), Some(Detected::Unknown));
        assert_eq!(route(&[("ANTHROPIC_AUTH_TOKEN", "t")]), Some(Detected::Unknown));
        assert_eq!(route(&[("CLAUDE_CODE_OAUTH_TOKEN", "t")]), Some(Detected::Unknown));
        assert_eq!(route(&[("CLAUDE_CODE_USE_VERTEX", "1")]), Some(Detected::Unknown));
    }

    #[test]
    fn every_other_provider_or_sign_in_variable_is_unknown() {
        for name in [
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_USE_GATEWAY",
            "ANTHROPIC_PROFILE",
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_IDENTITY_TOKEN",
            "ANTHROPIC_IDENTITY_TOKEN_FILE",
            "ANTHROPIC_UNIX_SOCKET",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_HOST_CREDS_FILE",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "ANTHROPIC_CONFIG_DIR",
            "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
            "CLAUDE_CODE_REMOTE_SETTINGS_PATH",
        ] {
            assert_eq!(route(&[(name, "1")]), Some(Detected::Unknown), "{name}");
        }
        assert_eq!(route(&[("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1")]), None);
        assert_eq!(route(&[("CLAUDE_CODE_USE_COWORK_PLUGINS", "1")]), None);
    }

    #[test]
    fn freellm_is_not_claimed_when_anything_contradicts_it() {
        let free = ("ANTHROPIC_BASE_URL", "http://127.0.0.1:31415");
        assert_eq!(route(&[free, ("ANTHROPIC_API_KEY", KEY)]), Some(Detected::ApiKey));
        let official = ("ANTHROPIC_BASE_URL", "https://api.anthropic.com");
        assert_eq!(route(&[free, official]), Some(Detected::Unknown));
        assert_eq!(route(&[free, ("ANTHROPIC_BASE_URL", "http://other:1")]), Some(Detected::Unknown));
    }

    #[test]
    fn claudians_config_folder_cannot_be_followed() {
        let text = r#"{"sharedEnvironmentVariables":"CLAUDE_CONFIG_DIR=D:\\other"}"#;
        assert_eq!(traits_from_claudian(text, &freellm()).route(), Some(Detected::Unknown));
    }

    #[test]
    fn a_plan_that_may_bill_by_use_is_not_max() {
        for (plan, expected) in [("max", Detected::Max), ("pro", Detected::Max), ("team", Detected::Max), ("enterprise", Detected::Unverified)] {
            let answer = format!(r#"{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"{plan}"}}"#);
            assert_eq!(account_from_auth_status(&answer), expected, "{plan}");
        }
    }

    #[test]
    fn settings_env_and_key_helper_count() {
        let f = freellm();
        let helper = traits_from_settings(r#"{"apiKeyHelper":"get-key.cmd"}"#, &f);
        assert_eq!(helper.route(), Some(Detected::ApiKey));
        let env = traits_from_settings(r#"{"env":{"ANTHROPIC_API_KEY":"x"}}"#, &f);
        assert_eq!(env.route(), Some(Detected::ApiKey));
        let other = traits_from_settings(r#"{"env":{"CONTEXT7_API_KEY":"x"},"permissions":{}}"#, &f);
        assert_eq!(other.route(), None);
        assert_eq!(traits_from_settings("{ broken", &f).route(), Some(Detected::Unknown));
    }

    #[test]
    fn claudian_environment_text_counts() {
        let f = freellm();
        let shared = r#"{"sharedEnvironmentVariables":"export ANTHROPIC_API_KEY=\"abc\"\nFOO=1"}"#;
        assert_eq!(traits_from_claudian(shared, &f).route(), Some(Detected::ApiKey));
        let provider = r#"{"providerConfigs":{"claude":{"environmentVariables":"ANTHROPIC_BASE_URL=http://127.0.0.1:31415"}}}"#;
        assert_eq!(traits_from_claudian(provider, &f).route(), Some(Detected::FreeLlm));
        let none = r#"{"sharedEnvironmentVariables":"","providerConfigs":{"omp":{"environmentVariables":"ANTHROPIC_API_KEY=x"}}}"#;
        assert_eq!(traits_from_claudian(none, &f).route(), None);
    }

    #[test]
    fn only_the_exact_subscription_answer_is_max() {
        let max = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max","email":"x@example.com"}"#;
        assert_eq!(account_from_auth_status(max), Detected::Max);
        let key = r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","apiKeySource":"ANTHROPIC_API_KEY"}"#;
        assert_eq!(account_from_auth_status(key), Detected::ApiKey);
        let cloud = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"bedrock","subscriptionType":"max"}"#;
        assert_eq!(account_from_auth_status(cloud), Detected::Unknown);
        for unclear in [
            r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}"#,
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#,
            r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#,
            "Not logged in",
            "",
        ] {
            assert_eq!(account_from_auth_status(unclear), Detected::Unverified, "{unclear}");
        }
    }

    #[test]
    fn the_most_expensive_process_wins_and_differences_are_flagged() {
        use Detected::*;
        assert_eq!(combine([]), None);
        assert_eq!(combine([Max, Max]), Some((Max, false)));
        assert_eq!(combine([Max, ApiKey, FreeLlm]), Some((ApiKey, true)));
        assert_eq!(combine([FreeLlm, Unknown]), Some((Unknown, true)));
        assert_eq!(combine([ApiKey, Max]), Some((ApiKey, true)));
        assert_eq!(combine([Max, Unverified]), Some((Unverified, true)));
        assert_eq!(combine([FreeLlm, Unverified]), Some((Unverified, true)));
    }
}
