use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderId {
    Codex,
    Claude,
    Grok,
    Glm,
    Kimi,
    Cursor,
    Devin,
    Antigravity,
    Deepseek,
    Minimax,
}

impl ProviderId {
    /// 展示顺序：各处的卡片顺序、`--snapshot` 与缓存的稳定落盘顺序都用它。
    /// 并行取数回来的是完成顺序，不按它排序卡片会每轮跳位置。
    ///
    /// 这里是顺序的唯一真相源：`ordinal()` 由它推导，取数分发也遍历它。
    /// 新增平台只需在这里插入一行；漏掉会被 `parse_filter` 的交叉测试发现。
    pub const ALL: &'static [ProviderId] = &[
        Self::Codex,
        Self::Claude,
        Self::Grok,
        Self::Glm,
        Self::Kimi,
        Self::Cursor,
        Self::Devin,
        Self::Antigravity,
        Self::Deepseek,
        Self::Minimax,
    ];

    /// 在 `ALL` 里的下标，用作稳定排序键。由 `ALL` 推导，不另存一份顺序，
    /// 避免两处顺序漂移导致卡片排序静默错乱。
    pub fn ordinal(self) -> usize {
        Self::ALL
            .iter()
            .position(|provider| *provider == self)
            .unwrap_or(usize::MAX)
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Grok => "Grok",
            Self::Glm => "GLM",
            Self::Kimi => "Kimi",
            Self::Cursor => "Cursor",
            Self::Devin => "Devin",
            Self::Antigravity => "Google Antigravity",
            Self::Deepseek => "DeepSeek",
            Self::Minimax => "MiniMax",
        }
    }

    pub fn parse_filter(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codex" | "openai" | "openai-codex" | "chatgpt" => Some(Self::Codex),
            "claude" | "anthropic" | "claude-code" => Some(Self::Claude),
            "grok" | "xai" | "xai-oauth" => Some(Self::Grok),
            "glm" | "zhipu" | "zhipu-coding-plan" | "zai" => Some(Self::Glm),
            "kimi" | "kimi-code" | "kimi-for-coding" => Some(Self::Kimi),
            "cursor" => Some(Self::Cursor),
            "devin" | "devin-cli" | "cognition" => Some(Self::Devin),
            "antigravity" | "google-antigravity" => Some(Self::Antigravity),
            "deepseek" => Some(Self::Deepseek),
            "minimax" | "minimax-code-cn" => Some(Self::Minimax),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub id: String,
    pub label: String,
    pub used_fraction: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<DateTime<Utc>>,
    /// 当前额度窗口可用的手动重置卡次数；未查询到库存时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_left: Option<i64>,
    /// 可用重置卡中最早一张的到期时间（官网 expireTime，北京时间语义）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_expire: Option<DateTime<Utc>>,
}

impl QuotaWindow {
    pub fn from_used_percent(
        id: &str,
        label: &str,
        used_percent: f64,
        reset_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            used_fraction: (used_percent / 100.0).clamp(0.0, 1.0),
            used: None,
            limit: None,
            unit: Some("percent".into()),
            reset_at,
            resets_left: None,
            resets_expire: None,
        }
    }

    pub fn from_used_limit(
        id: &str,
        label: &str,
        used: f64,
        limit: f64,
        unit: &str,
        reset_at: Option<DateTime<Utc>>,
    ) -> Self {
        let used_fraction = if limit > 0.0 {
            (used / limit).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            id: id.to_string(),
            label: label.to_string(),
            used_fraction,
            used: Some(used),
            limit: Some(limit),
            unit: Some(unit.into()),
            reset_at,
            resets_left: None,
            resets_expire: None,
        }
    }
}

/// Codex 的额外积分余额与 DeepSeek 的账户余额，不是限流窗口的剩余百分比或重置次数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "balance", rename_all = "snake_case")]
pub enum CreditBalance {
    Limited(f64),
    Unlimited,
    /// API 账户余额，各币种独立显示，不能互相相加。
    Money(Vec<MoneyBalance>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MoneyBalance {
    pub amount: f64,
    pub currency: String,
}

/// 一条 token 用量汇总：来自本机 OMP 会话扫描或服务端用量接口。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    /// "1d" | "7d" | "30d" | "all"。
    pub id: String,
    /// 快照输出用的英文说明（界面文案在展示层按 id 生成）。
    pub label: String,
    /// "local"（本机 OMP 会话）| "remote"（服务端接口）。
    pub source: String,
    pub total_tokens: u64,
    /// 可选的细分子组，如 Antigravity 下的 "gemini" 与 "claude_gpt"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<UsageModel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageModel {
    pub name: String,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderReport {
    pub provider: ProviderId,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// 剩余限流重置次数（目前只有 Codex 提供）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_left: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_balance: Option<CreditBalance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Vec<UsageRow>>,
    pub windows: Vec<QuotaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub fetched_at: DateTime<Utc>,
}

impl ProviderReport {
    pub fn ok(
        provider: ProviderId,
        title: impl Into<String>,
        identity: Option<String>,
        plan: Option<String>,
        windows: Vec<QuotaWindow>,
    ) -> Self {
        Self {
            provider,
            title: title.into(),
            identity,
            plan,
            resets_left: None,
            credit_balance: None,
            usage: None,
            windows,
            error: None,
            fetched_at: Utc::now(),
        }
    }

    pub fn err(provider: ProviderId, identity: Option<String>, error: impl Into<String>) -> Self {
        Self {
            provider,
            title: provider.title().to_string(),
            identity,
            plan: None,
            resets_left: None,
            usage: None,
            credit_balance: None,
            windows: Vec::new(),
            error: Some(error.into()),
            fetched_at: Utc::now(),
        }
    }

    pub fn missing(provider: ProviderId) -> Self {
        Self::err(provider, None, "no credential found")
    }

    /// 已取得可展示的数据；余额型平台没有额度窗口。
    pub fn has_data(&self) -> bool {
        !self.windows.is_empty() || self.credit_balance.is_some()
    }

    /// omp 中没有该平台授权（区别于抓取失败等临时错误）。
    pub fn is_missing(&self) -> bool {
        self.error.as_deref() == Some("no credential found")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub fetched_at: DateTime<Utc>,
    pub reports: Vec<ProviderReport>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinal_follows_all_order() {
        for (index, provider) in ProviderId::ALL.iter().enumerate() {
            assert_eq!(
                provider.ordinal(),
                index,
                "{provider:?} 的 ordinal 与 ALL 顺序不一致"
            );
        }
    }

    #[test]
    fn all_has_no_duplicates() {
        let mut ordinals: Vec<usize> = ProviderId::ALL.iter().map(|p| p.ordinal()).collect();
        ordinals.sort_unstable();
        ordinals.dedup();
        assert_eq!(ordinals.len(), ProviderId::ALL.len(), "ALL 里有重复平台");
    }

    /// `parse_filter` 的别名表和 `ALL` 互相交叉验证：别名解析出的平台必须出现在
    /// `ALL` 里。否则新增平台时只加了别名却漏了 `ALL`，`ordinal()` 会落到
    /// `usize::MAX`，卡片排到最后，而没有任何报错。
    #[test]
    fn every_alias_resolves_to_a_provider_in_all() {
        for alias in [
            "codex",
            "claude",
            "grok",
            "glm",
            "kimi",
            "cursor",
            "devin",
            "antigravity",
            "deepseek",
            "minimax",
        ] {
            let provider =
                ProviderId::parse_filter(alias).unwrap_or_else(|| panic!("{alias} 无法解析"));
            assert!(
                ProviderId::ALL.contains(&provider),
                "{alias} 解析出的 {provider:?} 不在 ALL 里"
            );
        }
    }

    #[test]
    fn parse_filter_is_case_insensitive_and_trims() {
        assert_eq!(
            ProviderId::parse_filter("  Codex "),
            Some(ProviderId::Codex)
        );
        assert_eq!(ProviderId::parse_filter("GLM"), Some(ProviderId::Glm));
        assert_eq!(ProviderId::parse_filter("nope"), None);
        assert_eq!(ProviderId::parse_filter(""), None);
    }
}
