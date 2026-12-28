//! End-to-end tests: a real server on an ephemeral port, driven over TCP with
//! the protocol crate.

use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mygraph::{Config, Database, PropertyMap, Value};
use mygraph_protocol::{read_frame, write_frame, MessageType, Payload};

struct Client {
    stream: TcpStream,
    next_id: u32,
}

impl Client {
    fn connect(addr: &str) -> Client {
        let mut c = Client { stream: TcpStream::connect(addr).unwrap(), next_id: 1 };
        let (t, p) = c.request(MessageType::Hello, Payload::new().with("client", "test"));
        assert_eq!(t, MessageType::Hello);
        assert_eq!(p.get("protocol"), Some(&Value::Integer(1)));
        c
    }

    fn request(&mut self, t: MessageType, p: Payload) -> (MessageType, Payload) {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(&mut self.stream, t as u8, id, &p.encode().unwrap()).unwrap();
        let f = read_frame(&mut self.stream).unwrap().expect("response");
        assert_eq!(f.request_id, id);
        (MessageType::from_u8(f.message_type).unwrap(), Payload::decode(&f.payload).unwrap())
    }

    fn query(&mut self, q: &str, params: PropertyMap) -> (MessageType, Payload) {
        self.request(MessageType::Query, Payload::new().with("query", q).with("params", Value::Map(params)))
    }

    fn rows(&mut self, q: &str) -> Vec<Value> {
        let (t, p) = self.query(q, PropertyMap::new());
        assert_eq!(t, MessageType::QueryResult, "{p:?}");
        match p.get("rows") {
            Some(Value::List(rows)) => rows.clone(),
            other => panic!("rows: {other:?}"),
        }
    }
}

fn start() -> String {
    serve(Database::in_memory().unwrap())
}

fn serve(db: Database) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let db = Arc::new(db);
    thread::spawn(move || mygraph_server::serve(listener, db));
    addr
}

#[test]
fn crud_over_the_wire() {
    let addr = start();
    let mut c = Client::connect(&addr);
    let params = PropertyMap::from([("name".into(), Value::from("Alice")), ("age".into(), Value::from(25))]);
    let (t, p) = c.query("CREATE (u:User {name: $name, age: $age}) RETURN u", params);
    assert_eq!(t, MessageType::QueryResult);
    let Some(Value::List(rows)) = p.get("rows") else { panic!() };
    let Value::List(row) = &rows[0] else { panic!() };
    let node = row[0].as_node().expect("node value");
    assert_eq!(node.labels, vec!["User".to_string()]);
    assert_eq!(node.properties.get("age"), Some(&Value::Integer(25)));
    let Some(Value::Map(stats)) = p.get("stats") else { panic!() };
    assert_eq!(stats.get("nodes_created"), Some(&Value::Integer(1)));

    c.rows("MATCH (u:User) SET u.age = 26");
    assert_eq!(c.rows("MATCH (u:User) RETURN u.age"), vec![Value::List(vec![Value::Integer(26)])]);
    c.rows("MATCH (u:User) DETACH DELETE u");
    assert_eq!(c.rows("MATCH (u:User) RETURN count(u)"), vec![Value::List(vec![Value::Integer(0)])]);
}

#[test]
fn errors_keep_the_connection_open() {
    let addr = start();
    let mut c = Client::connect(&addr);
    let (t, p) = c.query("MATCH (n RETURN n", PropertyMap::new());
    assert_eq!(t, MessageType::Error);
    assert_eq!(p.get("code"), Some(&Value::from("Syntax")));
    assert!(p.get("line").is_some());
    let (t, _) = c.request(MessageType::Ping, Payload::new());
    assert_eq!(t, MessageType::Pong);
}

#[test]
fn transactions_commit_rollback_and_disconnect() {
    let addr = start();
    let mut c = Client::connect(&addr);
    assert_eq!(c.request(MessageType::Begin, Payload::new()).0, MessageType::Ok);
    c.rows("CREATE (:T {v: 1})");
    assert_eq!(c.request(MessageType::Rollback, Payload::new()).0, MessageType::Ok);
    assert_eq!(c.rows("MATCH (n:T) RETURN count(n)"), vec![Value::List(vec![Value::Integer(0)])]);

    // Cypher-text BEGIN/COMMIT behave like the messages.
    c.rows("BEGIN");
    c.rows("CREATE (:T {v: 2})");
    c.rows("COMMIT");
    assert_eq!(c.request(MessageType::Commit, Payload::new()).0, MessageType::Error);

    // A transaction left open by a closed connection is rolled back.
    let mut d = Client::connect(&addr);
    d.request(MessageType::Begin, Payload::new());
    d.rows("CREATE (:T {v: 3})");
    drop(d);
    assert_eq!(c.rows("MATCH (n:T) RETURN count(n)"), vec![Value::List(vec![Value::Integer(1)])]);
    assert_eq!(c.request(MessageType::Goodbye, Payload::new()).0, MessageType::Ok);
}

#[test]
fn use_database_is_per_connection() {
    let addr = start();
    let mut a = Client::connect(&addr);
    let mut b = Client::connect(&addr);
    a.rows("CREATE DATABASE other");
    let (_, p) = a.query("USE DATABASE other", PropertyMap::new());
    assert_eq!(p.get("database"), Some(&Value::from("other")));
    let (_, p) = b.query("RETURN 1", PropertyMap::new());
    assert_ne!(p.get("database"), Some(&Value::from("other")));
}

#[test]
fn handshake_is_required() {
    let addr = start();
    let mut s = TcpStream::connect(&addr).unwrap();
    write_frame(&mut s, MessageType::Ping as u8, 1, &Payload::new().encode().unwrap()).unwrap();
    let f = read_frame(&mut s).unwrap().unwrap();
    assert_eq!(f.message_type, MessageType::Error as u8);
    assert!(read_frame(&mut s).unwrap().is_none());
}

#[test]
fn a_deeply_nested_query_does_not_stop_the_server() {
    let addr = start();
    let mut c = Client::connect(&addr);
    let mut other = Client::connect(&addr);
    let q = format!("RETURN {}1{} AS x", "(".repeat(100_000), ")".repeat(100_000));
    let (t, p) = c.query(&q, PropertyMap::new());
    assert_eq!(t, MessageType::Error);
    assert_eq!(p.get("code"), Some(&Value::from("Syntax")));
    for client in [&mut c, &mut other] {
        assert_eq!(client.request(MessageType::Ping, Payload::new()).0, MessageType::Pong);
    }
}

#[test]
fn an_endless_query_stops_and_the_others_go_on() {
    let addr = serve(Database::open(Config::default().query_timeout(Duration::from_secs(1))).unwrap());
    let mut c = Client::connect(&addr);
    c.rows("UNWIND range(1, 14) AS i CREATE (:K {i: i})");
    c.rows("MATCH (a:K), (b:K) WHERE a.i <> b.i CREATE (a)-[:R]->(b)");
    let mut other = Client::connect(&addr);
    let endless = thread::spawn(move || {
        let (t, p) = c.query("MATCH (a:K)-[*]->(b:K) RETURN count(*)", PropertyMap::new());
        assert_eq!((t, p.get("code")), (MessageType::Error, Some(&Value::from("LimitExceeded"))));
        c // the connection is still usable
    });
    let mut served = 0;
    while !endless.is_finished() {
        assert_eq!(other.rows("MATCH (n:K) RETURN count(n)"), vec![Value::List(vec![Value::Integer(14)])]);
        served += 1;
    }
    assert!(served > 10, "only {served} queries served meanwhile");
    assert_eq!(endless.join().unwrap().rows("RETURN 1"), vec![Value::List(vec![Value::Integer(1)])]);
}

#[test]
fn a_query_with_too_many_rows_fails_and_the_others_go_on() {
    let addr = serve(Database::open(Config::default().query_max_rows(1_000)).unwrap());
    let (mut c, mut other) = (Client::connect(&addr), Client::connect(&addr));
    c.rows("UNWIND range(1, 100) AS i CREATE (:N {i: i})");
    let (t, p) = c.query("MATCH (a:N) WITH * MATCH (b:N) WITH * MATCH (c:N) RETURN count(*)", PropertyMap::new());
    assert_eq!((t, p.get("code")), (MessageType::Error, Some(&Value::from("LimitExceeded"))));
    let million = vec![Value::List(vec![Value::Integer(1_000_000)])];
    // searched together, the same rows are counted without keeping them
    for c in [&mut other, &mut c] {
        assert_eq!(c.rows("MATCH (a:N) MATCH (b:N) MATCH (c:N) RETURN count(*)"), million);
    }
}
