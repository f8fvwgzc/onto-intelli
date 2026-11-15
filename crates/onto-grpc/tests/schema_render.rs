//! `schema.render` on a real server (docs/design/TYPED.md section 9): the
//! `SchemaService/Render` rpc and its route row, and HTTP through the generic
//! `/v1/call/schema.render` route.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde_json::{Value, json};
use tokio::sync::oneshot;
use tonic::transport::Channel;

use onto_grpc::pb;
use onto_intelli::config::{Config, EXAMPLE_CONFIG, EXAMPLE_PROTO, EXAMPLE_PROTO_PATH};
use onto_intelli::{Intelli, seed};

struct Server {
    addr: SocketAddr,
    dir: PathBuf,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start() -> Server {
    let dir = std::env::temp_dir().join(format!("onto-grpc-render-{}", onto_intelli::core::time::new_id("t")));
    let proto = dir.join("protos").join(EXAMPLE_PROTO_PATH);
    std::fs::create_dir_all(proto.parent().unwrap()).unwrap();
    std::fs::write(&proto, EXAMPLE_PROTO).unwrap();
    let mut cfg = Config::from_toml(EXAMPLE_CONFIG).unwrap();
    cfg.base_dir = dir.clone();
    cfg.engine.storage = "memory".into();
    cfg.auth.mode = "dev".into();
    let intelli = Intelli::open(cfg).await.unwrap();
    seed::load_demo(&intelli, "acme").await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(onto_grpc::serve_on(intelli, listener, async {
        let _ = rx.await;
    }));
    Server { addr, dir, stop: Some(tx) }
}

async fn channel(addr: SocketAddr) -> Channel {
    Channel::from_shared(format!("http://{addr}")).unwrap().connect().await.unwrap()
}

#[test]
fn the_route_table_maps_schema_service_render_onto_schema_render() {
    let table = onto_grpc::RouteTable::build(&Config::default()).unwrap();
    let path = "/onto_intelli.v1.SchemaService/Render";
    let route = table.routes.get(path).expect("a built-in route");
    assert_eq!(route.action, "schema.render");
    assert!(route.builtin);
    let info = table.describe().into_iter().find(|r| r.path == path).expect("described");
    assert_eq!(info.input, "onto_intelli.v1.SchemaRenderRequest");
    assert_eq!(info.output, "onto_intelli.v1.SchemaRendering");
    assert_eq!(info.streaming, "unary");
    assert!(onto_intelli::actions::find("schema.render").is_some_and(|a| !a.write), "a listed read action");
}

#[tokio::test]
async fn schema_render_over_grpc_and_the_http_call_route() {
    let srv = start().await;
    let mut schema = pb::schema_service_client::SchemaServiceClient::new(channel(srv.addr).await);
    let focused = pb::SchemaRenderRequest { format: "compact".into(), kinds: vec!["issue".into()], max_bytes: None };
    let r = schema.render(focused).await.unwrap().into_inner();
    assert!(r.text.starts_with("// onto render: compact kinds=issue\n"), "{}", r.text);
    assert!(r.kinds.contains(&"issue".to_string()), "{:?}", r.kinds);
    assert!(!r.link_types.is_empty());
    assert!(!r.truncated && r.omitted.is_empty(), "no max_bytes is the default bound, which it fits");

    let cut = schema.render(pb::SchemaRenderRequest { max_bytes: Some(200), ..Default::default() }).await.unwrap();
    let cut = cut.into_inner();
    assert!(cut.text.len() <= 200, "{}", cut.text);
    assert!(cut.truncated && !cut.omitted.is_empty(), "{:?}", cut.omitted);

    let unknown = pb::SchemaRenderRequest { kinds: vec!["nope".into()], ..Default::default() };
    let err = schema.render(unknown).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");

    // The bound has presence: an explicit 0 is refused, as on every surface.
    let zero = pb::SchemaRenderRequest { max_bytes: Some(0), ..Default::default() };
    let err = schema.render(zero).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("max_bytes must be between 1 and 1048576"), "{err:?}");

    // HTTP serves the same action through the generic call route.
    let http = reqwest::Client::new();
    let url = format!("http://{}/v1/call/schema.render", srv.addr);
    let resp = http.post(&url).json(&json!({ "format": "compact", "kinds": ["issue"] })).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["text"], r.text.as_str());
    assert_eq!(v["kinds"], json!(r.kinds));
    assert_eq!(v["link_types"], json!(r.link_types));
    assert_eq!((v["truncated"].clone(), v["omitted"].clone()), (json!(false), json!([])));
    let bad = http.post(&url).json(&json!({ "max_bytes": 0 })).send().await.unwrap();
    assert_eq!(bad.status(), 400, "an explicit bound below 1 is refused over HTTP");
}
