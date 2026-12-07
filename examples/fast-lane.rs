//! Three nodes on this machine exchange status on the fast lane.
//!
//! Each node signs its status with its Vertex key and sends it straight to the others, outside
//! consensus. The same address book would also be passed to `Engine::start`; the lane listens on
//! each node's port plus the offset (1000 here).
//!
//!     cargo run --example fast-lane

use tashi_vertex::{Context, FastLane, KeySecret, Peers};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let context = Context::new()?;

    let keys: Vec<KeySecret> = (0..3).map(|_| KeySecret::generate()).collect();

    let mut peers = Peers::with_capacity(keys.len())?;
    for (i, key) in keys.iter().enumerate() {
        peers.insert(
            &format!("127.0.0.1:{}", 9600 + i),
            &key.public(),
            Default::default(),
        )?;
    }

    let lanes = keys
        .iter()
        .map(|key| FastLane::start(&context, key, &peers, 1000))
        .collect::<Result<Vec<_>, _>>()?;

    // A compact status: drone 0 searching at a position.
    let status = br#"{"id":0,"role":"search","lat":1.2931234,"lon":103.8501234,"alt":40}"#;
    lanes[0].send(status)?;

    for (i, lane) in lanes.iter().enumerate().skip(1) {
        let message = lane.recv().await?;
        println!(
            "node {i}: {} from node 0, seq {}, sent at {} ms",
            String::from_utf8_lossy(&message.data),
            message.seq,
            message.sent_ms
        );
    }

    Ok(())
}
