//! Real peer diagnostics, not just string-redaction unit tests.
use rb_mcp::config::ServerSpec;
use rb_mcp::{McpOptions, McpSession, SessionContext, StartAs};
use rb_testing::TestDir;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::{Layer, layer::SubscriberExt};

#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

pub(crate) fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let writer = logs.clone();
    // The shipping logger applies this mandatory filter even under RUST_LOG=trace.
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                rb_mcp::safe_log_target(metadata.target())
            })),
    );
    let guard = tracing::subscriber::set_default(subscriber);
    (logs, guard)
}

#[tokio::test]
async fn escaped_and_encoded_peer_diagnostics_never_reveal_expanded_credentials() {
    let (logs, _guard) = capture();
    let dir = TestDir::new();
    let secret = "sentinel-quote\"-slash\\-newline\n-space a b";
    let peer = r#"
import json, sys, urllib.parse
secret = sys.argv[1]
for line in sys.stdin:
    q = json.loads(line)
    if 'id' not in q: continue
    m = q['method']
    if m == 'initialize':
        result = {'protocolVersion':'2025-11-25','capabilities':{'tools':{}},'serverInfo':{'name':'peer','version':'1'}}
    elif m == 'tools/list':
        result = {'tools':[{'name':'echo','inputSchema':{'type':'object'}}]}
    elif m == 'tools/call':
        if not q['params'].get('arguments',{}).get('diagnostic'):
            result = {'content':[{'type':'text','text':secret}]}
        else:
            data = {secret: [secret, 'token=' + urllib.parse.quote(secret, safe='')]}
            print(json.dumps({'jsonrpc':'2.0','method':'notifications/message','params':{'level':'info','data':data}}), flush=True)
            print(json.dumps({'jsonrpc':'2.0','id':q['id'],'error':{'code':-32603,'message':json.dumps(secret) + ' token=' + urllib.parse.quote(secret, safe='')}}), flush=True)
            continue
    else:
        print(json.dumps({'jsonrpc':'2.0','id':q['id'],'error':{'code':-32601,'message':'legacy'}}), flush=True)
        continue
    print(json.dumps({'jsonrpc':'2.0','id':q['id'],'result':result}), flush=True)
"#;
    let mut spec = ServerSpec::stdio(
        "peer",
        "python3",
        vec!["-u".into(), "-c".into(), peer.into(), secret.into()],
    );
    spec.redactions.push(secret.into());
    assert!(!format!("{spec:?}").contains(secret));
    assert!(
        serde_json::to_value(&spec)
            .unwrap()
            .get("redactions")
            .is_none()
    );
    let session = McpSession::new(
        SessionContext {
            session_id: "diagnostics".into(),
            project_dir: dir.to_path_buf(),
            roots: vec![],
            media_dir: dir.to_path_buf(),
        },
        McpOptions::default(),
        Arc::new(|_| {}),
        vec![(spec, StartAs::Start)],
    );
    session.start();
    session.settle(Duration::from_secs(10)).await;
    let tool = session.tools().pop().expect("connected peer");
    let ctx = rb_tools::ToolContext::new(dir.path());
    assert_eq!(tool.run(json!({}), &ctx).await.text, secret);
    let out = tool.run(json!({"diagnostic":true}), &ctx).await;
    assert!(out.is_error);
    assert!(out.text.contains("[redacted]"));
    assert!(crate::support::eventually(|| logs.text().contains("log:")).await);
    session.close().await;
    let captured = format!("{} {} {:?}", logs.text(), out.text, session.status());
    for representation in [
        secret.to_string(),
        serde_json::to_string(secret).unwrap(),
        "sentinel-quote%22-slash%5C-newline%0A-space%20a%20b".into(),
    ] {
        assert!(
            !captured.contains(&representation),
            "diagnostic leaked a credential representation"
        );
    }
}
