//! Wallet watch (the hub's wallets are float-only, ADR-0007): polls a Sui GraphQL endpoint for the balances of a few
//! public addresses and exposes them on the worker's `/metrics`, so the monitoring stack can warn **before** a depleted
//! float makes the daily snapshot export fail.
//!
//! One background task (not one query per scrape: a scrape every 15 s would hit the public endpoint 5,760 times a day
//! for a balance that changes a few times a month). The numbers are the readings of the last successful poll, with the
//! time of the last attempt and a failure counter so a dead endpoint is itself visible (a stale reading is never
//! presented as fresh). Only public addresses are configured; nothing here holds a key.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use content_hub_core::ident::is_sui_address;
use content_hub_publish::{Http, Request};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The coins that are always reported (zero when the wallet holds none): SUI by its one canonical type, WAL by the type
/// the operator configured (`WATCH_WAL_TYPE`: the WAL package differs per network). A coin is identified by its **full**
/// type, never by the last path segment: anyone can send a coin of their own type named `…::sui::SUI` to a public address,
/// and counting it would hide a depleted float from the balance alerts.
const COINS: [&str; 2] = ["SUI", "WAL"];

/// The canonical type of SUI.
const SUI_TYPE: &str = "0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI";

/// `0xPACKAGE::module::Name` with the package address lower-cased and padded to 64 hex digits (how the GraphQL endpoint prints
/// it); `None` for anything else (generics, other separators, an address longer than 64 digits or not hex).
pub fn canonical_coin_type(text: &str) -> Option<String> {
    let mut parts = text.trim().split("::");
    let (package, module, name) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let hex = package.strip_prefix("0x")?;
    let ident = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if hex.is_empty() || hex.len() > 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) || !ident(module) || !ident(name)
    {
        return None;
    }
    Some(format!("0x{:0>64}::{module}::{name}", hex.to_ascii_lowercase()))
}

/// What to watch and how often.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// A Sui GraphQL endpoint (https, e.g. `https://graphql.testnet.sui.io/graphql`).
    pub graphql_url: String,
    /// The wallets to watch.
    pub wallets: Vec<Wallet>,
    /// How often to poll.
    pub every: Duration,
    /// The canonical type of WAL on the watched network ([`canonical_coin_type`]).
    pub wal_type: String,
}

/// One watched wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wallet {
    /// A short label for the metric (`publisher`).
    pub label: String,
    /// The wallet's Sui address, lower-case.
    pub address: String,
}

/// Parse `label=0xaddress,label=0xaddress` (what `WATCH_WALLETS` holds). Labels are `[a-z][a-z0-9_-]{0,31}`, addresses
/// `0x` and 64 hex digits, each label and address at most once; at most ten wallets.
pub fn parse_wallets(text: &str) -> Result<Vec<Wallet>, String> {
    let mut out: Vec<Wallet> = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (label, address) = part.split_once('=').ok_or_else(|| format!("'{part}' is not label=0xaddress"))?;
        let label_ok = !label.is_empty()
            && label.len() <= 32
            && label.starts_with(|c: char| c.is_ascii_lowercase())
            && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !label_ok {
            return Err(format!("label '{label}' must be lower-case letters, digits, '_' or '-' (at most 32)"));
        }
        if !is_sui_address(address) {
            return Err(format!("'{address}' is not a Sui address (0x and 64 hex digits)"));
        }
        if out.iter().any(|w| w.label == label || w.address == address) {
            return Err(format!("'{label}' or its address is listed twice"));
        }
        out.push(Wallet { label: label.to_owned(), address: address.to_ascii_lowercase() });
    }
    if out.len() > 10 {
        return Err("at most ten wallets".into());
    }
    Ok(out)
}

/// The last readings of one wallet.
#[derive(Debug, Clone, Default)]
struct WalletState {
    /// Balance per coin name, in the coin's smallest unit (MIST, FROST), from the last successful poll.
    balances: BTreeMap<String, u128>,
    /// Unix seconds of the last successful poll (0: never).
    ok_at: i64,
    /// Unix seconds of the last attempt (0: never).
    tried_at: i64,
    /// How many polls failed.
    failures: u64,
}

/// The shared readings: written by [`run`], read by `/metrics`.
#[derive(Debug, Default)]
pub struct Watch {
    /// The readings by label, each with the wallet's address.
    state: RwLock<BTreeMap<String, (String, WalletState)>>,
}

impl Watch {
    /// An empty set of readings for these wallets.
    pub fn new(wallets: &[Wallet]) -> Watch {
        let state = wallets.iter().map(|w| (w.label.clone(), (w.address.clone(), WalletState::default()))).collect();
        Watch { state: RwLock::new(state) }
    }

    /// Record the result of one poll (a failure is counted and logged without the address).
    fn record(&self, label: &str, result: Result<BTreeMap<String, u128>, String>, now: i64) {
        let Ok(mut g) = self.state.write() else { return };
        if let Some((_, s)) = g.get_mut(label) {
            s.tried_at = now;
            match result {
                Ok(b) => {
                    s.balances = b;
                    s.ok_at = now;
                }
                Err(e) => {
                    s.failures += 1;
                    tracing::warn!(wallet = label, error = %e, "wallet balance check failed");
                }
            }
        }
    }

    /// The exposition text of the readings (empty when nothing is watched).
    pub fn render(&self) -> String {
        // A poisoned lock means a panic elsewhere; metrics fall back to empty rather than panic here.
        let Ok(g) = self.state.read() else { return String::new() };
        // No wallets, no metric families.
        if g.is_empty() {
            return String::new();
        }
        let mut o = String::new();
        let _ = writeln!(
            o,
            "# HELP content_hub_wallet_balance Balance of a watched wallet in the coin's smallest unit (MIST for SUI, FROST for WAL), from the last successful check.\n# TYPE content_hub_wallet_balance gauge"
        );
        for (label, (address, s)) in g.iter() {
            // Every watched coin is always reported, zero when the wallet holds none, so an alert can fire on zero.
            for coin in COINS {
                let v = s.balances.get(coin).copied().unwrap_or(0);
                let _ = writeln!(
                    o,
                    "content_hub_wallet_balance{{wallet=\"{label}\",address=\"{address}\",coin=\"{coin}\"}} {v}"
                );
            }
        }
        let _ = writeln!(
            o,
            "# HELP content_hub_wallet_checked_timestamp_seconds Unix time of the last SUCCESSFUL balance check (0: never).\n# TYPE content_hub_wallet_checked_timestamp_seconds gauge"
        );
        for (label, (_, s)) in g.iter() {
            let _ = writeln!(o, "content_hub_wallet_checked_timestamp_seconds{{wallet=\"{label}\"}} {}", s.ok_at);
        }
        let _ = writeln!(
            o,
            "# HELP content_hub_wallet_check_failures_total Balance checks that failed since this process started.\n# TYPE content_hub_wallet_check_failures_total counter"
        );
        for (label, (_, s)) in g.iter() {
            let _ = writeln!(o, "content_hub_wallet_check_failures_total{{wallet=\"{label}\"}} {}", s.failures);
        }
        o
    }
}

/// The GraphQL request for one address's balances.
fn query(address: &str) -> Value {
    json!({
        // The address is a variable, never spliced into the query text.
        "query": "query($a: SuiAddress!) { address(address: $a) { balances { nodes { coinType { repr } totalBalance } } } }",
        "variables": { "a": address }
    })
}

/// The balances in a GraphQL reply, by coin name: `SUI` for the canonical SUI type and `WAL` for `wal_type`; coins of any other
/// type are ignored. A sum that does not fit in 128 bits is a failed check (the endpoint's reply is not trusted to be sane).
pub fn parse_balances(body: &str, wal_type: &str) -> Result<BTreeMap<String, u128>, String> {
    // The reply is not repeated in the error: only what was wrong.
    let v: Value = serde_json::from_str(body).map_err(|_| "the reply is not JSON".to_owned())?;
    if let Some(e) = v.get("errors").and_then(Value::as_array).and_then(|a| a.first()) {
        let m = e.get("message").and_then(Value::as_str).unwrap_or("an error");
        // The endpoint's message is kept short.
        return Err(format!("GraphQL error: {}", m.chars().take(120).collect::<String>()));
    }
    // A known address that has never held a coin may be answered with `address: null`: that is a zero balance, not a failure.
    let address =
        v.get("data").and_then(|d| d.get("address")).ok_or_else(|| "the reply has no data.address".to_owned())?;
    let mut out = BTreeMap::new();
    if address.is_null() {
        return Ok(out);
    }
    // The balances are a list of coin types with totals.
    let nodes = address
        .pointer("/balances/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "the reply has no balances".to_owned())?;
    for n in nodes {
        let ty = n
            .pointer("/coinType/repr")
            .and_then(Value::as_str)
            .ok_or_else(|| "a balance has no coin type".to_owned())?;
        let total = n
            .get("totalBalance")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u128>().ok())
            .ok_or_else(|| "a balance is not a number".to_owned())?;
        // A coin counts only if its full type is the canonical SUI type or the configured WAL type.
        let name = match canonical_coin_type(ty) {
            Some(t) if t == SUI_TYPE => "SUI",
            Some(t) if t == wal_type => "WAL",
            _ => continue,
        };
        let sum = out.entry(name.to_owned()).or_insert(0u128);
        // Several entries of one type are summed; an overflow is a failed check, not a wrap.
        *sum = sum.checked_add(total).ok_or_else(|| "a balance overflows".to_owned())?;
    }
    Ok(out)
}

/// Check every wallet once and record the results.
pub async fn poll_once(http: &Http, cfg: &WatchConfig, watch: &Watch) {
    for w in &cfg.wallets {
        let result = match http.send(Request::post(cfg.graphql_url.clone(), query(&w.address))).await {
            // Only a 200 is read; any other status is a failed check named by its code.
            Ok(r) if r.status == 200 => parse_balances(&r.body, &cfg.wal_type),
            Ok(r) => Err(format!("HTTP {}", r.status)),
            // A transport failure is named by its class, without the URL.
            Err(f) => Err(format!("{f:?}")),
        };
        watch.record(&w.label, result, OffsetDateTime::now_utc().unix_timestamp());
    }
}

/// Poll until `stop` turns true (the first poll is immediate).
pub async fn run(http: Http, cfg: WatchConfig, watch: Arc<Watch>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        poll_once(&http, &cfg, &watch).await;
        tokio::select! {
            // Wait for the next poll, or for the stop signal, whichever is first.
            () = tokio::time::sleep(cfg.every) => {}
            _ = stop.changed() => {}
        }
        if *stop.borrow() {
            return;
        }
    }
}

/// Unit tests for this module.
#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::post;

    /// The WAL coin type the tests configure.
    const WAL: &str = "0x8270feb7375eee355e64fdb69c50abb6b5f9393a722883c1cf45f8e26048810a::wal::WAL";
    /// SUI written in full.
    const SUI_LONG: &str = "0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI";
    /// A Sui address.
    const A: &str = "0x664266bc48766e8b8eb1701f5d646895e27c09d184ab0cc678c492dd82b42fe5";
    /// Another address (the framework package's).
    const B: &str = "0x0000000000000000000000000000000000000000000000000000000000000002";

    /// Wallets are parsed strictly.
    #[test]
    fn wallets_are_parsed_strictly() {
        // Spaces around a pair are allowed.
        let ok = parse_wallets(&format!("publisher={A}, relay={B}")).expect("parses");
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0], Wallet { label: "publisher".into(), address: A.into() });
        // No wallets is a valid setting: nothing is watched.
        assert_eq!(parse_wallets("").expect("empty is fine"), vec![]);
        for bad in [
            // No address.
            "publisher".to_owned(),
            // A label must be lower case.
            format!("Publisher={A}"),
            // A label must start with a letter.
            format!("1pub={A}"),
            // A short address.
            "publisher=0x12".to_owned(),
            // The same label twice.
            format!("a={A},a={B}"),
            // The same address twice.
            format!("a={A},b={A}"),
            format!("a b={A}"),
        ] {
            assert!(parse_wallets(&bad).is_err(), "{bad}");
        }
        // Eleven wallets are one too many.
        let many: Vec<String> = (0..11).map(|i| format!("w{i}=0x{i:064x}")).collect();
        assert!(parse_wallets(&many.join(",")).is_err(), "more than ten");
    }

    /// Balances are read by coin name.
    #[test]
    fn balances_are_read_by_coin_name() {
        let body = r#"{"data":{"address":{"balances":{"nodes":[
            {"coinType":{"repr":"0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI"},"totalBalance":"1782817884"},
            {"coinType":{"repr":"0x8270feb7375eee355e64fdb69c50abb6b5f9393a722883c1cf45f8e26048810a::wal::WAL"},"totalBalance":"800000000"}]}}}}"#;
        let b = parse_balances(body, WAL).expect("parses");
        assert_eq!(b.get("SUI"), Some(&1_782_817_884));
        assert_eq!(b.get("WAL"), Some(&800_000_000));
        // An address that never held a coin is a zero balance, not an error.
        assert_eq!(parse_balances(r#"{"data":{"address":null}}"#, WAL).expect("null address is zero"), BTreeMap::new());
        for bad in [
            "nope",
            // A GraphQL error body.
            r#"{"errors":[{"message":"rate limited"}]}"#,
            // No address in the data.
            r#"{"data":{}}"#,
            r#"{"data":{"address":{"balances":{"nodes":[{"coinType":{"repr":"x::y::Z"},"totalBalance":"-1"}]}}}}"#,
        ] {
            assert!(parse_balances(bad, WAL).is_err(), "{bad}");
        }
    }

    /// A coin is identified by its full type not its name.
    #[test]
    fn a_coin_is_identified_by_its_full_type_not_its_name() {
        // Anyone can send a coin of their own type, named like SUI or WAL, to a public address: it must not count.
        // Four entries: two look-alike coins and the two real ones.
        let body = format!(
            r#"{{"data":{{"address":{{"balances":{{"nodes":[
            {{"coinType":{{"repr":"0xdead::sui::SUI"}},"totalBalance":"1000000000000000000"}},
            {{"coinType":{{"repr":"0xbeef::wal::WAL"}},"totalBalance":"1000000000000000000"}},
            {{"coinType":{{"repr":"{SUI_LONG}"}},"totalBalance":"7"}},
            {{"coinType":{{"repr":"{WAL}"}},"totalBalance":"9"}}]}}}}}}}}"#
        );
        let b = parse_balances(&body, WAL).expect("parses");
        // Only the real types are counted, so a flood of look-alike coins cannot hide a depleted float.
        assert_eq!(b, BTreeMap::from([("SUI".to_owned(), 7), ("WAL".to_owned(), 9)]));
        // A short-form SUI type is the same coin; an unconfigured WAL type reads as none.
        let short =
            r#"{"data":{"address":{"balances":{"nodes":[{"coinType":{"repr":"0x2::sui::SUI"},"totalBalance":"5"}]}}}}"#;
        assert_eq!(parse_balances(short, "0x1::wal::WAL").expect("parses").get("SUI"), Some(&5));
        // Two entries of one type that do not fit in 128 bits are a failed check, not a panic or a wrap.
        // The largest 128-bit number plus one is an overflow.
        let big = u128::MAX.to_string();
        let over = format!(
            r#"{{"data":{{"address":{{"balances":{{"nodes":[
            {{"coinType":{{"repr":"{SUI_LONG}"}},"totalBalance":"{big}"}},
            {{"coinType":{{"repr":"{SUI_LONG}"}},"totalBalance":"1"}}]}}}}}}}}"#
        );
        assert!(parse_balances(&over, WAL).is_err());
    }

    /// Coin types are canonicalised strictly.
    #[test]
    fn coin_types_are_canonicalised_strictly() {
        assert_eq!(canonical_coin_type("0x2::sui::SUI").as_deref(), Some(SUI_LONG));
        assert_eq!(canonical_coin_type(SUI_LONG).as_deref(), Some(SUI_LONG));
        // The package address of the WAL type.
        let package = WAL.trim_start_matches("0x").split("::").next().unwrap_or_default();
        assert_eq!(canonical_coin_type(&format!("0x{}::wal::WAL", package.to_uppercase())).as_deref(), Some(WAL));
        for bad in [
            "",
            "sui::SUI",
            "0x2::sui",
            "0x2::sui::SUI::x",
            // A generic type is not a plain coin type.
            "0x2::sui::SUI<0x2::sui::SUI>",
            "0xzz::a::B",
            // No `0x` prefix.
            "2::sui::SUI",
            "0x::a::B",
            // An identifier cannot start with a digit.
            "0x2::1a::B",
        ] {
            assert!(canonical_coin_type(bad).is_none(), "{bad}");
        }
        assert!(canonical_coin_type(&format!("0x{}::a::B", "1".repeat(65))).is_none());
    }

    /// Missing coins read as zero and a failed check is visible.
    #[test]
    fn missing_coins_read_as_zero_and_a_failed_check_is_visible() {
        let w = Watch::new(&[Wallet { label: "publisher".into(), address: A.into() }]);
        let text = w.render();
        assert!(
            text.contains(&format!(
                "content_hub_wallet_balance{{wallet=\"publisher\",address=\"{A}\",coin=\"WAL\"}} 0"
            ))
        );
        assert!(text.contains("content_hub_wallet_checked_timestamp_seconds{wallet=\"publisher\"} 0"));
        w.record("publisher", Ok(BTreeMap::from([("SUI".to_owned(), 5)])), 100);
        // A later failed check keeps the old reading and counts the failure.
        w.record("publisher", Err("down".into()), 200);
        let text = w.render();
        // The reading of the last SUCCESSFUL check stays; its age and the failure count say it is stale.
        assert!(text.contains("coin=\"SUI\"} 5"));
        assert!(text.contains("content_hub_wallet_checked_timestamp_seconds{wallet=\"publisher\"} 100"));
        assert!(text.contains("content_hub_wallet_check_failures_total{wallet=\"publisher\"} 1"));
        assert!(Watch::new(&[]).render().is_empty());
    }

    /// A mock GraphQL endpoint that answers every request with a fixed status and body, and checks the address is sent as a variable; returns its URL.
    async fn graphql(reply: &'static str, status: u16) -> String {
        let app = Router::new().route(
            "/graphql",
            post(move |axum::Json(q): axum::Json<Value>| async move {
                // The request names the address as a variable (never spliced into the query text).
                assert!(q["variables"]["a"].as_str().is_some_and(|a| a.starts_with("0x")));
                assert!(!q["query"].as_str().unwrap_or_default().contains("0x"));
                (axum::http::StatusCode::from_u16(status).expect("status"), reply)
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        format!("http://{addr}/graphql")
    }

    /// A poll records balances and a bad reply counts as a failure.
    #[tokio::test]
    async fn a_poll_records_balances_and_a_bad_reply_counts_as_a_failure() {
        // A client that may reach the local mock.
        let http = Http::unchecked_for_tests(Duration::from_secs(5));
        let good = graphql(
            r#"{"data":{"address":{"balances":{"nodes":[{"coinType":{"repr":"0x2::sui::SUI"},"totalBalance":"42"}]}}}}"#,
            200,
        )
        .await;
        let wallets = vec![Wallet { label: "publisher".into(), address: A.into() }];
        let watch = Watch::new(&wallets);
        poll_once(
            &http,
            &WatchConfig {
                graphql_url: good,
                wallets: wallets.clone(),
                every: Duration::from_secs(60),
                wal_type: WAL.into(),
            },
            &watch,
        )
        .await;
        assert!(watch.render().contains("coin=\"SUI\"} 42"));

        let bad = graphql("oops", 503).await;
        poll_once(
            &http,
            &WatchConfig { graphql_url: bad, wallets, every: Duration::from_secs(60), wal_type: WAL.into() },
            &watch,
        )
        .await;
        let text = watch.render();
        assert!(text.contains("coin=\"SUI\"} 42"), "the last good reading stays");
        assert!(text.contains("content_hub_wallet_check_failures_total{wallet=\"publisher\"} 1"));
    }

    /// The production client calls only public https.
    #[tokio::test]
    async fn the_production_client_calls_only_public_https() {
        // A configured URL on a private address is refused by the checked client: nothing is read, one failure is counted.
        let http = Http::new().expect("client");
        let wallets = vec![Wallet { label: "publisher".into(), address: A.into() }];
        let watch = Watch::new(&wallets);
        let cfg = WatchConfig {
            graphql_url: "https://10.0.0.1/graphql".into(),
            wallets,
            every: Duration::from_secs(60),
            wal_type: WAL.into(),
        };
        poll_once(&http, &cfg, &watch).await;
        assert!(watch.render().contains("content_hub_wallet_check_failures_total{wallet=\"publisher\"} 1"));
    }
}
