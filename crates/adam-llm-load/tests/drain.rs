//! The drain closes both ends' connections. Own test binary, so the descriptor count of this process is not
//! disturbed by another test.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use adam_llm_load::clients::{Client, Control, Mode, Stats, stop_and_release};
use adam_llm_load::stub::{Stub, StubConfig, answer_text};
use tokio::net::TcpListener;
use tokio::sync::watch;

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_clients_and_the_stub_closes_every_connection() {
    let tokens = 3;
    let stub = Stub::new(StubConfig {
        tokens,
        tps: 1000.0,
        pause_secs: 0,
        fail_pct: 0,
        close_pct: 0,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = tokio::spawn(Arc::clone(&stub).serve(listener));

    let baseline = open_fds();
    let clients = 40;
    let http = reqwest::Client::builder().http1_only().build().unwrap();
    let stats = Arc::new(Stats::default());
    let (tx, rx) = watch::channel(Control::default());
    let expected = Arc::new(answer_text(tokens));
    for index in 0..clients {
        let client = Client {
            index,
            http: http.clone(),
            url: format!("http://127.0.0.1:{port}/v1/responses"),
            model: "m".to_owned(),
            mode: Mode::Sse,
            tokens,
            expected: Arc::clone(&expected),
            leaver: false,
        };
        tokio::spawn(client.run(Arc::clone(&stats), rx.clone()));
    }
    tx.send_modify(|c| c.target = clients);
    while stats.whole.load(Ordering::Relaxed) < 2 * clients as u64 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Streams are being held, and idle keep-alive connections wait in the pool: both ends hold descriptors.
    assert!(
        open_fds() > baseline + clients,
        "{} descriptors, baseline {baseline}",
        open_fds()
    );

    let open = stop_and_release(&tx, &stats, vec![http], Duration::from_secs(10)).await;
    assert_eq!(open, 0);
    stub.close_connections();
    tokio::time::timeout(Duration::from_secs(10), served)
        .await
        .expect("serve returns once its connections closed")
        .unwrap()
        .unwrap();
    let mut left = open_fds();
    for _ in 0..50 {
        if left <= baseline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = open_fds();
    }
    assert!(
        left <= baseline,
        "{left} descriptors after, baseline {baseline}"
    );
}
