//! `location.split`:把落进这条 location 的请求分到几个**预配置的 upstream** 上。
//!
//! 口径见 [docs/04-features.md](../docs/04-features.md) 的「对外流量切分」一节。四条要紧的:
//!
//! - **稳定优先于均匀**。同一个身份要一直落在同一个桶里,否则灰度对同一个人会变成两个版本轮流
//!   出现。判据是 `hash(salt + 身份)`,不是随机数。
//! - **改权重只动边界**。桶按文件里写的顺序排成一条累计线段,身份落在自己那个点上;把 10% 加到
//!   20% 只会把边界右边那一截换到新桶,已经在中段的人不动。要重洗所有人换盐。
//! - **切不出来就不切**。身份缺失(没有那个头、没有那个 cookie、`key: none`)时返回 `None`,
//!   请求走 location 自己的 `upstream`。把无身份的请求哈希成一个空串灌进第一桶,是最容易在上线
//!   当天才发现的错。
//! - **钉桶的条件只认精确值**。灰度要的是「这个人固定在这一桶」,前缀与正则留给配置的人自己判,
//!   而「客户端自己能写的头能不能当身份」是 `check` 该出声的事(见 `Config::validate`)。

use std::hash::{Hash, Hasher};
use std::net::IpAddr;

use http::header::{HeaderMap, HeaderName};

use crate::config::{SplitConfig, SplitRule as SplitRuleConfig};

/// 按什么分。
enum SplitKey {
    /// 不抽签:只有 `rules` 生效。
    None,
    /// 客户端地址(`ctx.client_ip`,已经过 `real_ip_from` 那道处理)。
    Ip,
    Header(HeaderName),
    Cookie(Box<str>),
}

/// 一条钉桶规则:条件全中才算命中。
struct Rule {
    conditions: Vec<Condition>,
    upstream: Box<str>,
}

enum Condition {
    Header(HeaderName, Box<str>),
    Cookie(Box<str>, Box<str>),
}

/// 抽签用的点数,**固定**一万。这是「改权重只动边界」的全部机关:身份的位置由
/// `hash(salt + 身份) % POINTS` 决定,而这一格不随权重变。要是改成 `% 权重合计`,权重一改
/// 每个人的点都会被重新映射,灰度里的人就被整片挤出去(实测 10%→20% 会赶走 8% 的老灰度用户)。
const POINTS: u64 = 10_000;

/// 编译好的切分。`edges` 是累计点线段:`(上界, 组名)`,按文件里写的顺序,最后一格的上界就是
/// `POINTS`。顺序也是口径:调顺序 = 换人。
pub(crate) struct Split {
    key: SplitKey,
    salt: Box<str>,
    rules: Vec<Rule>,
    edges: Vec<(u64, Box<str>)>,
}

impl Split {
    /// 把配置编译成运行时形状。头名与 cookie 名在这里定死:一个写错的名字该在 `check` 里说话,
    /// 不该在请求路径上被静悄悄当成「不命中」。
    pub(crate) fn compile(where_id: &str, cfg: &SplitConfig) -> Result<Split, String> {
        let key = match cfg.key.as_str() {
            "" | "ip" => SplitKey::Ip,
            "none" => SplitKey::None,
            other => match other.split_once(':') {
                Some(("header", name)) => {
                    SplitKey::Header(HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                        format!("{where_id} `split.key` header `{name}` is not a valid header name")
                    })?)
                }
                Some(("cookie", name)) => SplitKey::Cookie(name.into()),
                // `validate` 已经拦过;这里再兜一层是因为编译期拿不到那份校验的借用。
                _ => {
                    return Err(format!(
                        "{where_id} `split.key` must be `ip`, `none`, `header:<名>` or `cookie:<名>`, got `{other}`"
                    ));
                }
            },
        };

        let mut rules = Vec::with_capacity(cfg.rules.len());
        for rule in &cfg.rules {
            rules.push(Rule {
                conditions: conditions(where_id, rule)?,
                upstream: rule.upstream.as_str().into(),
            });
        }

        Ok(Split {
            key,
            salt: cfg.salt.as_str().into(),
            rules,
            edges: share_edges(&cfg.weights),
        })
    }

    /// 这一发该去哪个组。`None` 是「切不出来」,调用方用 location 自己的 `upstream`。
    pub(crate) fn target(&self, headers: &HeaderMap, client_ip: Option<IpAddr>) -> Option<&str> {
        for rule in &self.rules {
            if rule.conditions.iter().all(|c| c.matches(headers)) {
                return Some(rule.upstream.as_ref());
            }
        }
        if self.edges.is_empty() {
            return None;
        }
        let identity = self.identity(headers, client_ip)?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // 盐在前:换盐要能把所有人重洗一遍,而桶的顺序不动。分隔符是为了「盐以身份开头」的
        // 两种拼法不该撞在同一个点上。
        self.salt.hash(&mut hasher);
        "\u{1}".hash(&mut hasher);
        identity.hash(&mut hasher);
        let point = hasher.finish() % POINTS;
        self.edges
            .iter()
            .find(|(edge, _)| point < *edge)
            .map(|(_, name)| name.as_ref())
    }

    /// 抽签用的身份。取不到就返回 `None` —— 宁可不切。
    fn identity(&self, headers: &HeaderMap, client_ip: Option<IpAddr>) -> Option<String> {
        match &self.key {
            SplitKey::None => None,
            SplitKey::Ip => client_ip.map(|ip| ip.to_string()),
            SplitKey::Header(name) => headers
                .get_all(name)
                .iter()
                .next()
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string()),
            SplitKey::Cookie(name) => cookie_of(headers)
                .and_then(|raw| cookie_value(raw, name))
                .map(|v| v.to_string()),
        }
    }
}

fn conditions(where_id: &str, rule: &SplitRuleConfig) -> Result<Vec<Condition>, String> {
    let mut out = Vec::new();
    for (name, value) in &rule.when.header {
        let parsed = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{where_id} `split.rules` header `{name}`: 不是合法头名"))?;
        out.push(Condition::Header(parsed, value.as_str().into()));
    }
    for (name, value) in &rule.when.cookie {
        out.push(Condition::Cookie(
            name.as_str().into(),
            value.as_str().into(),
        ));
    }
    Ok(out)
}

impl Condition {
    fn matches(&self, headers: &HeaderMap) -> bool {
        match self {
            // 同名多头按不命中处理:`get` 只回第一条,而「带两个 X-Beta 的请求」多半是被谁加过
            // 料的请求,不该被钉进灰度桶。
            Condition::Header(name, want) => match headers.get_all(name).iter().next() {
                Some(got) if headers.get_all(name).iter().count() == 1 => {
                    got.to_str().unwrap_or_default() == want.as_ref()
                }
                _ => false,
            },
            Condition::Cookie(name, want) => cookie_of(headers)
                .and_then(|raw| cookie_value(raw, name))
                .is_some_and(|got| got == want.as_ref()),
        }
    }
}

/// 把相对权重摊到固定的 `POINTS` 个点上:先按整数摊,余下的点给「差得最远」的桶(最大余数法),
/// 最后一格的上界钉死在 `POINTS`。为什么不用百分比写死:那样加一个桶就得重排所有数字;为什么
/// 不直接按权重取模:见 [`POINTS`]。
fn share_edges(weights: &[crate::config::SplitWeight]) -> Vec<(u64, Box<str>)> {
    if weights.is_empty() {
        return Vec::new();
    }
    let total: u128 = weights.iter().map(|w| u128::from(w.weight)).sum();
    if total == 0 {
        return Vec::new();
    }
    let mut shares: Vec<(u64, u64)> = weights
        .iter()
        .map(|w| {
            let scaled = u128::from(w.weight) * u128::from(POINTS) / total;
            let rest = u128::from(w.weight) * u128::from(POINTS) % total;
            (
                u64::try_from(scaled).unwrap_or(0),
                u64::try_from(rest).unwrap_or(0),
            )
        })
        .collect();
    // 整数摊完剩下的点:谁的小数部分大谁先拿(同分按文件顺序,免得同一份配置两次启动摊得不一样)。
    let used: u64 = shares.iter().map(|(share, _)| *share).sum();
    let mut left = POINTS.saturating_sub(used);
    let mut order: Vec<usize> = (0..shares.len()).collect();
    order.sort_by(|a, b| shares[*b].1.cmp(&shares[*a].1).then_with(|| a.cmp(b)));
    let mut at = 0;
    while left > 0 && !order.is_empty() {
        shares[order[at % order.len()]].0 += 1;
        left -= 1;
        at += 1;
    }
    let mut edge = 0u64;
    let mut edges = Vec::with_capacity(shares.len());
    for (n, (share, _)) in shares.iter().enumerate() {
        edge = edge.saturating_add(*share);
        if n + 1 == shares.len() {
            edge = POINTS; // 摊不满或摊过头都在这一格收口,线段必须正好铺满。
        }
        edges.push((edge, weights[n].upstream.as_str().into()));
    }
    edges
}

/// `Cookie:` 那一行的原文。非 ASCII 的 cookie 头不是错误,但切不了桶:回 `None` 让调用方按
/// 「没有身份」处理。
fn cookie_of(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
}

/// 从 `Cookie:` 原文里取一个 cookie 的值。按网景那套 `name=value` 用 `;` 分开数,不去重、不解
/// 百分号:会话 id 与灰度开关都长得这个样子,而多解一层会让「同一个 cookie 的两种写法」落进
/// 不同桶。返回的切片借自 `raw`,所以调用方得让那一行原文活着。
fn cookie_value<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    raw.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        if key.trim() != name {
            return None;
        }
        let value = value.trim();
        Some(
            value
                .strip_prefix('"')
                .unwrap_or(value)
                .strip_suffix('"')
                .unwrap_or(value),
        )
    })
}

#[test]
fn the_same_identity_stays_in_its_bucket_and_a_weight_change_moves_only_the_edge() {
    let compile = |canary: u64, salt: &str| {
        Split::compile(
            "test",
            &SplitConfig {
                key: "header:x-user".into(),
                salt: salt.into(),
                rules: Vec::new(),
                weights: vec![
                    crate::config::SplitWeight {
                        upstream: "stable".into(),
                        weight: 90,
                    },
                    crate::config::SplitWeight {
                        upstream: "canary".into(),
                        weight: canary,
                    },
                ],
            },
        )
        .unwrap()
    };
    let headers = |user: &str| {
        let mut h = HeaderMap::new();
        h.insert(
            "x-user",
            http::HeaderValue::from_str(user).expect("test value"),
        );
        h
    };
    let split = compile(10, "v1");
    // 十万个身份各切两次:同一个身份必须两次同桶。
    let mut canary = 0;
    for n in 0..100_000u32 {
        let who = format!("user-{n}");
        let first = split.target(&headers(&who), None).expect("有身份就该有桶");
        let second = split.target(&headers(&who), None).expect("同上");
        assert_eq!(first, second, "{who} 两次切到了不同的桶");
        if first == "canary" {
            canary += 1;
        }
    }
    // 90:10 的份额:允许 ±1 个百分点的哈希偏差。
    assert!(
        (9_000..11_000).contains(&canary),
        "10% 的桶实得 {canary}/100000"
    );

    // 把灰度从 10% 加到 20%:原来在灰度里的人必须还在,原来在 stable 里的人可以被拉进来。
    let before: Vec<&'static str> = (0..100_000u32)
        .map(|n| format!("user-{n}"))
        .map(|who| {
            let h = headers(&who);
            // 组名来自配置里的常量,这里为了断言方便按指针比。
            let got = split.target(&h, None).unwrap_or("stable");
            if got == "canary" { "canary" } else { "stable" }
        })
        .collect();
    let grown = compile(20, "v1");
    let mut moved_out = 0;
    let mut moved_in = 0;
    for n in 0..100_000u32 {
        let who = format!("user-{n}");
        let now = grown.target(&headers(&who), None).unwrap_or("stable");
        match (before[n as usize], now) {
            ("canary", "stable") => moved_out += 1,
            ("stable", "canary") => moved_in += 1,
            _ => {}
        }
    }
    assert_eq!(moved_out, 0, "加权重把灰度里的人挤出去了:{moved_out} 个");
    assert!(moved_in > 0, "加了权重却一个人都没多,那这一格没生效");

    // 换盐 = 重洗。
    let resalted = compile(10, "v2");
    let moved = (0..100_000u32)
        .map(|n| format!("user-{n}"))
        .filter(|who| {
            let before = split.target(&headers(who), None).unwrap_or("stable");
            let now = resalted.target(&headers(who), None).unwrap_or("stable");
            before != now
        })
        .count();
    assert!(moved > 1_000, "换盐之后几乎没人换桶({moved}),那盐没进哈希");
}

#[test]
fn a_missing_identity_is_not_split_at_all() {
    let split = Split::compile(
        "test",
        &SplitConfig {
            key: "cookie:beta".into(),
            salt: "v1".into(),
            rules: Vec::new(),
            weights: vec![crate::config::SplitWeight {
                upstream: "canary".into(),
                weight: 1,
            }],
        },
    )
    .unwrap();
    assert_eq!(
        split.target(&HeaderMap::new(), None),
        None,
        "没有 cookie 就该不切"
    );
    let mut h = HeaderMap::new();
    h.insert(
        http::header::COOKIE,
        http::HeaderValue::from_static("session=abc; beta=on"),
    );
    // 只有一个桶时,有身份的人全进去。
    assert_eq!(split.target(&h, None), Some("canary"));
}

#[test]
fn rules_pin_before_the_dice_get_rolled() {
    let split = Split::compile(
        "test",
        &SplitConfig {
            key: "ip".into(),
            salt: "v1".into(),
            rules: vec![SplitRuleConfig {
                when: crate::config::SplitWhen {
                    header: [("x-beta".into(), "1".into())].into_iter().collect(),
                    cookie: [("team".into(), "core".into())].into_iter().collect(),
                },
                upstream: "canary".into(),
            }],
            weights: vec![crate::config::SplitWeight {
                upstream: "stable".into(),
                weight: 1,
            }],
        },
    )
    .unwrap();
    let client: Option<std::net::IpAddr> = Some("203.0.113.7".parse().expect("test address"));
    let mut both = HeaderMap::new();
    both.insert("x-beta", http::HeaderValue::from_static("1"));
    both.insert(
        http::header::COOKIE,
        http::HeaderValue::from_static("team=core"),
    );
    assert_eq!(
        split.target(&both, client),
        Some("canary"),
        "条件全中就该钉住"
    );

    // 条件是「与」:只中一个不算命中,这一发回到抽签(这里只有一个桶,于是回 stable)。
    let mut half = HeaderMap::new();
    half.insert("x-beta", http::HeaderValue::from_static("1"));
    assert_eq!(
        split.target(&half, client),
        Some("stable"),
        "条件只中一半不算命中,这一发回到抽签"
    );

    // 同名多头不命中:那是被人加过料的请求。
    let mut doubled = HeaderMap::new();
    doubled.append("x-beta", http::HeaderValue::from_static("1"));
    doubled.append("x-beta", http::HeaderValue::from_static("0"));
    doubled.insert(
        http::header::COOKIE,
        http::HeaderValue::from_static("team=core"),
    );
    assert_eq!(
        split.target(&doubled, client),
        Some("stable"),
        "同名多头不该被钉住"
    );
}
