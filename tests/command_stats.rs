// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{integer, ok, queued, Client, Reply};
use common::Server;
use std::collections::BTreeMap;

/// `(calls, rejected_calls, failed_calls)`; timings vary, so tests check them separately.
type Counts = (u64, u64, u64);

fn info(client: &mut Client, sections: &[&[u8]]) -> String {
    let mut command = vec![b"INFO".as_slice()];
    command.extend_from_slice(sections);
    match client.call(&command) {
        Reply::Bulk(Some(report)) => String::from_utf8(report).unwrap(),
        other => panic!("expected an INFO report, got {other:?}"),
    }
}

/// Parse every row strictly, so a malformed field fails the test.
fn rows(report: &str) -> Vec<(String, BTreeMap<String, String>)> {
    report
        .lines()
        .filter_map(|line| line.strip_prefix("cmdstat_"))
        .map(|line| {
            let (name, fields) = line.split_once(':').unwrap();
            let fields: Vec<_> = fields
                .split(',')
                .map(|field| field.split_once('=').unwrap())
                .collect();
            let names: Vec<_> = fields.iter().map(|(name, _)| *name).collect();
            assert_eq!(
                names,
                [
                    "calls",
                    "usec",
                    "usec_per_call",
                    "rejected_calls",
                    "failed_calls"
                ]
            );
            let fields = fields
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            (name.to_owned(), fields)
        })
        .collect()
}

/// Counters without the bookkeeping commands the tests issue themselves.
fn counts(client: &mut Client) -> BTreeMap<String, Counts> {
    rows(&info(client, &[b"commandstats"]))
        .into_iter()
        .filter(|(name, _)| name != "info" && name != "config|resetstat")
        .map(|(name, fields)| {
            let number = |field: &str| fields[field].parse().unwrap();
            let counts = (
                number("calls"),
                number("rejected_calls"),
                number("failed_calls"),
            );
            (name, counts)
        })
        .collect()
}

fn expected(rows: &[(&str, Counts)]) -> BTreeMap<String, Counts> {
    rows.iter()
        .map(|(name, counts)| ((*name).to_owned(), *counts))
        .collect()
}

fn reset(client: &mut Client) {
    assert_eq!(client.call(&[b"CONFIG", b"RESETSTAT"]), ok());
}

fn error_starts_with(reply: Reply, prefix: &[u8]) {
    assert!(
        matches!(&reply, Reply::Error(message) if message.starts_with(prefix)),
        "{reply:?}"
    );
}

#[test]
fn successful_calls_are_counted_per_lowercase_command_name() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(info(&mut client, &[b"commandstats"]), "# Commandstats\r\n");
    reset(&mut client);

    assert_eq!(client.call(&[b"SET", b"k", b"v"]), ok());
    client.call(&[b"GET", b"k"]);
    client.call(&[b"gEt", b"missing"]);
    client.call(&[b"CLIENT", b"ID"]);
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("client|id", (1, 0, 0)),
            ("get", (2, 0, 0)),
            ("set", (1, 0, 0)),
        ])
    );
}

#[test]
fn rejected_and_failed_calls_are_counted_separately() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    reset(&mut client);

    // Declared arity is checked before execution, so these are not calls.
    error_starts_with(client.call(&[b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"CONFIG", b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"CONFIG"]), b"ERR wrong number");
    // ReRu words some arity errors differently; they are still refusals.
    error_starts_with(client.call(&[b"XREAD"]), b"ERR");
    error_starts_with(client.call(&[b"XTRIM", b"k"]), b"ERR");
    error_starts_with(client.call(&[b"PUBSUB", b"NUMPAT", b"x"]), b"ERR");
    // These satisfy the declared arity and fail while running.
    error_starts_with(client.call(&[b"LPUSH", b"k", b"x"]), b"WRONGTYPE");
    error_starts_with(
        client.call(&[b"MSET", b"a", b"1", b"b"]),
        b"ERR wrong number",
    );
    // Redis keeps no row for a name it cannot resolve.
    error_starts_with(client.call(&[b"NOPE"]), b"ERR unknown command");
    client.call(&[b"CLIENT", b"BOGUS"]);

    assert_eq!(
        counts(&mut client),
        expected(&[
            ("config", (0, 1, 0)),
            ("config|get", (0, 1, 0)),
            ("get", (0, 1, 0)),
            ("lpush", (1, 0, 1)),
            ("mset", (1, 0, 1)),
            ("pubsub|numpat", (0, 1, 0)),
            ("xread", (0, 1, 0)),
            ("xtrim", (0, 1, 0)),
        ])
    );
}

#[test]
fn transactions_count_queued_commands_when_they_execute() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    reset(&mut client);

    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    error_starts_with(client.call(&[b"GET"]), b"ERR wrong number");
    error_starts_with(client.call(&[b"EXEC"]), b"EXECABORT");
    // The queued GET never ran.
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("exec", (1, 0, 1)),
            ("get", (0, 1, 0)),
            ("multi", (1, 0, 0)),
        ])
    );
    reset(&mut client);

    assert_eq!(client.call(&[b"MULTI"]), ok());
    error_starts_with(client.call(&[b"MULTI"]), b"ERR MULTI");
    error_starts_with(client.call(&[b"WATCH", b"k"]), b"ERR WATCH");
    assert_eq!(client.call(&[b"GET", b"k"]), queued());
    assert_eq!(client.call(&[b"LPUSH", b"k", b"x"]), queued());
    assert!(matches!(client.call(&[b"EXEC"]), Reply::Array(Some(_))));
    error_starts_with(client.call(&[b"EXEC"]), b"ERR EXEC without MULTI");
    assert_eq!(
        counts(&mut client),
        expected(&[
            ("exec", (2, 0, 1)),
            ("get", (1, 0, 0)),
            ("lpush", (1, 0, 1)),
            ("multi", (2, 0, 1)),
            ("watch", (1, 0, 1)),
        ])
    );
}

#[test]
fn unauthenticated_and_out_of_memory_commands_are_rejected() {
    let server = Server::start_with(&["--requirepass", "secret", "--maxmemory", "200"]);
    let mut client = Client::new(&server);
    error_starts_with(client.call(&[b"GET", b"k"]), b"NOAUTH");
    assert_eq!(client.call(&[b"AUTH", b"secret"]), ok());
    error_starts_with(client.call(&[b"SET", b"k", &[b'x'; 500]]), b"OOM");
    assert_eq!(
        counts(&mut client),
        expected(&[("auth", (1, 0, 0)), ("get", (0, 1, 0)), ("set", (0, 1, 0)),])
    );
}

#[test]
fn subscribed_connections_count_pubsub_commands_and_context_rejections() {
    let server = Server::start();
    let mut subscriber = Client::new(&server);
    let mut observer = Client::new(&server);
    subscriber.call(&[b"SUBSCRIBE", b"news"]);
    subscriber.call(&[b"PING"]);
    error_starts_with(subscriber.call(&[b"GET", b"k"]), b"ERR Can't execute");
    assert_eq!(
        subscriber.call(&[b"RESET"]),
        Reply::Simple(b"RESET".to_vec())
    );
    error_starts_with(subscriber.call(&[b"SUBSCRIBE"]), b"ERR wrong number");
    error_starts_with(subscriber.call(&[b"RESET", b"x"]), b"ERR wrong number");
    assert_eq!(subscriber.call(&[b"QUIT"]), ok());
    assert_eq!(
        counts(&mut observer),
        expected(&[
            ("get", (0, 1, 0)),
            ("ping", (1, 0, 0)),
            ("quit", (1, 0, 0)),
            ("reset", (1, 1, 0)),
            ("subscribe", (1, 1, 0)),
        ])
    );
}

#[test]
fn blocked_time_is_not_reported_as_execution_time() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(
        client.call(&[b"BLPOP", b"empty", b"0.05"]),
        Reply::Array(None)
    );
    let report = info(&mut client, &[b"commandstats"]);
    assert!(
        report.contains(
            "cmdstat_blpop:calls=1,usec=0,usec_per_call=0.00,rejected_calls=0,failed_calls=0\r\n"
        ),
        "{report}"
    );
}

#[test]
fn resetstat_clears_the_section_then_counts_itself() {
    let server = Server::start();
    let mut client = Client::new(&server);
    client.call(&[b"SET", b"k", b"v"]);
    client.call(&[b"GET"]);
    reset(&mut client);
    let names: Vec<_> = rows(&info(&mut client, &[b"commandstats"]))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["config|resetstat"]);
}

#[test]
fn rows_are_sorted_and_the_section_is_opt_in() {
    let server = Server::start();
    let mut client = Client::new(&server);
    for index in 0..200u32 {
        let key = index.to_string();
        assert_eq!(client.call(&[b"SADD", b"s", key.as_bytes()]), integer(1));
    }
    client.call(&[b"GET", b"k"]);
    for sections in [vec![], vec![b"default".as_slice()], vec![b"stats"]] {
        assert!(!info(&mut client, &sections).contains("Commandstats"));
    }
    for sections in [
        vec![b"COMMANDSTATS".as_slice()],
        vec![b"all"],
        vec![b"everything"],
        vec![b"commandstats", b"keyspace"],
    ] {
        let report = info(&mut client, &sections);
        assert_eq!(report.matches("# Commandstats\r\n").count(), 1);
        let rows = rows(&report);
        let names: Vec<_> = rows.iter().map(|(name, _)| name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        let (_, sadd) = rows.iter().find(|(name, _)| name == "sadd").unwrap();
        let usec: u64 = sadd["usec"].parse().unwrap();
        assert!(usec > 0, "200 writes cannot take less than a microsecond");
        assert_eq!(sadd["usec_per_call"], format!("{:.2}", usec as f64 / 200.0));
        if let Some((before, _)) = report.split_once("# Keyspace") {
            assert!(before.ends_with("\r\n\r\n"));
        }
    }
}

#[test]
fn writes_refused_by_a_replica_are_rejected() {
    let primary = Server::start();
    let port = primary.port.to_string();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut client = Client::new(&replica);
    error_starts_with(client.call(&[b"SET", b"k", b"v"]), b"READONLY");
    client.call(&[b"GET", b"k"]);
    assert_eq!(
        counts(&mut client),
        expected(&[("get", (1, 0, 0)), ("set", (0, 1, 0))])
    );
}

#[test]
fn counters_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let key = b"reru-diff:commandstats".as_slice();
    let commands: &[&[&[u8]]] = &[
        &[b"DEL", key],
        &[b"CONFIG", b"RESETSTAT"],
        &[b"SET", key, b"v"],
        &[b"GET", key],
        &[b"GET"],
        &[b"GET", key, b"extra"],
        &[b"SET", key, b"v", b"BOGUS"],
        &[b"MSET", key, b"1", b"odd"],
        &[b"LPUSH", key, b"x"],
        &[b"NOPE"],
        &[b"CLIENT"],
        &[b"CLIENT", b"BOGUS"],
        &[b"CLIENT", b"ID"],
        &[b"CONFIG", b"GET"],
        &[b"OBJECT"],
        &[b"PUBSUB"],
        &[b"PUBSUB", b"NUMPAT"],
        &[b"PUBSUB", b"NUMPAT", b"extra"],
        &[b"PUBSUB", b"CHANNELS", b"a", b"b"],
        &[b"SLOWLOG", b"GET", b"1", b"2"],
        &[b"SLOWLOG", b"LEN", b"extra"],
        &[b"XREAD"],
        &[b"XTRIM", key],
        &[b"ACL"],
        &[b"ACL", b"WHOAMI", b"extra"],
        &[b"MULTI"],
        &[b"MULTI"],
        &[b"WATCH", key],
        &[b"GET", key],
        &[b"LPUSH", key, b"x"],
        &[b"EXEC"],
        &[b"EXEC"],
        &[b"MULTI"],
        &[b"GET"],
        &[b"SET", key, b"never"],
        &[b"EXEC"],
        &[b"DISCARD"],
        &[b"MULTI"],
        &[b"EXEC", b"extra"],
        &[b"BLPOP", b"reru-diff:commandstats:none", b"0.01"],
        &[b"SUBSCRIBE", b"reru-diff:commandstats"],
        &[b"GET", key],
        &[b"PING"],
        &[b"RESET", b"extra"],
        &[b"RESET"],
        &[b"DEL", key],
    ];
    for command in commands {
        ours.call(command);
        redis.call(command);
    }
    assert_eq!(counts(&mut ours), counts(&mut redis));
}

#[test]
fn exec_time_includes_the_commands_it_runs() {
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"MULTI"]), ok());
    for index in 0..200u32 {
        let member = index.to_string();
        assert_eq!(client.call(&[b"SADD", b"s", member.as_bytes()]), queued());
    }
    client.call(&[b"EXEC"]);
    let rows: BTreeMap<_, _> = rows(&info(&mut client, &[b"commandstats"]))
        .into_iter()
        .collect();
    let usec = |name: &str| rows[name]["usec"].parse::<u64>().unwrap();
    assert!(usec("sadd") > 0);
    assert!(usec("exec") >= usec("sadd"));
}
