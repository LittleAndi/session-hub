//! What the sessions run on: the sign-in, the subscription and how much of it is used.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub email: Option<String>,
    /// `team`, `max` and so on.
    pub plan: Option<String>,
    pub limits: Vec<Limit>,
    /// The plan is used up, and what runs now costs extra.
    pub beyond: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    /// For how long it counts.
    pub window: Window,
    /// From 0 to 100.
    pub used: f64,
    /// Seconds since 1970.
    pub resets: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    FiveHours,
    Week,
}

impl Account {
    /// From Claude Code's answer to `initialize`.
    pub fn signed_in(&mut self, answer: &Value) {
        let s = |k: &str| answer["account"][k].as_str().map(String::from);
        self.email = s("email").or(self.email.take());
        self.plan = s("subscriptionType").or(self.plan.take());
    }

    /// From Claude Code's answer to `get_usage`.
    pub fn used(&mut self, answer: &Value) {
        if let Some(plan) = answer["subscription_type"].as_str() {
            self.plan = Some(plan.into());
        }
        let limit = |key: &str, window| {
            let v = &answer["rate_limits"][key];
            Some(Limit {
                window,
                used: v["utilization"].as_f64()?,
                resets: v["resets_at"].as_str().and_then(seconds),
            })
        };
        let all = [
            limit("five_hour", Window::FiveHours),
            limit("seven_day", Window::Week),
        ];
        // An answer without them doesn't mean that they are gone.
        if all.iter().any(Option::is_some) {
            self.limits = all.into_iter().flatten().collect();
        }
    }

    /// From a `rate_limit_event`.
    pub fn told(&mut self, info: &Value) {
        self.beyond = info["isUsingOverage"] == true || info["overageInUse"] == true;
    }
}

/// Where the API key that a session runs on comes from. `None` when it runs on the subscription.
pub fn api_key(init: &Value) -> Option<String> {
    let source = init["apiKeySource"].as_str()?;
    (!matches!(source, "none" | "oauth" | "")).then(|| source.into())
}

/// `2026-12-30T19:00:00.1+01:00` as seconds since 1970.
fn seconds(iso: &str) -> Option<u64> {
    let n = |from: usize, to: usize| iso.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let time = n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?;
    let zone = iso
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes().first() {
        None | Some(b'Z') => 0,
        Some(sign) => {
            let part = |from: usize, to: usize| zone.get(from..to)?.parse::<i64>().ok();
            let ahead = part(1, 3)? * 3600 + part(4, 6)? * 60;
            if *sign == b'-' { -ahead } else { ahead }
        }
    };
    // Years that begin in March have the leap day last.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (m * 153 + 2) / 5 + day - 1 - 719_468;
    u64::try_from(days * 86_400 + time - offset).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn times() {
        assert_eq!(seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(seconds("2024-02-29T12:00:00+00:00"), Some(1_709_208_000));
        assert_eq!(
            seconds("2026-12-30T19:00:00.123456+01:00"),
            Some(1_798_653_600)
        );
        assert_eq!(seconds("soon"), None);
    }

    #[test]
    fn reads_what_claude_code_says() {
        let mut a = Account::default();
        a.signed_in(&json!({"account":{"email":"a@example.com","subscriptionType":"team"}}));
        a.used(&json!({"subscription_type":"team","rate_limits":{
            "five_hour":{"utilization":43,"resets_at":"1970-01-01T01:00:00Z"},"seven_day":null}}));
        let limit = Limit {
            window: Window::FiveHours,
            used: 43.0,
            resets: Some(3600),
        };
        assert_eq!(a.limits, [limit]);
        a.used(&json!({"subscription_type":null,"rate_limits":null}));
        assert_eq!((a.limits.len(), a.plan.as_deref()), (1, Some("team")));
        a.told(&json!({"status":"allowed","isUsingOverage":true}));
        assert!(a.beyond);
        a.told(&json!({"status":"allowed"}));
        assert!(!a.beyond);
    }

    #[test]
    fn a_key_is_told_from_the_subscription() {
        assert_eq!(api_key(&json!({"apiKeySource":"none"})), None);
        assert_eq!(api_key(&json!({})), None);
        let helper = json!({"apiKeySource":"apiKeyHelper"});
        assert_eq!(api_key(&helper).as_deref(), Some("apiKeyHelper"));
    }
}
