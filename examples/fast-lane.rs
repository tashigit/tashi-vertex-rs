//! Three nodes on this machine exchange status on the fast lane.
//!
//! Each node signs its status with its Vertex key and sends it straight to the others, outside
//! consensus. The same address book would also be passed to `Engine::start`; the lane listens on
//! each node's port plus the offset (1000 here).
//!
//! Messages are queued in a lane from the moment it starts until they are read, with only the
//! newest one kept per sender, so nothing has to be waiting in `recv` when a message arrives.
//!
//!     cargo run --example fast-lane

use std::time::Duration;

use tashi_vertex::{Context, FastLane, FastMessage, KeySecret, Peers};

fn print(node: usize, message: &FastMessage) {
    println!(
        "node {node}: {} (seq {}, sent at {} ms)",
        String::from_utf8_lossy(&message.data),
        message.seq,
        message.sent_ms
    );
}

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

    // Node 0 sends before anyone reads. Its status waits in the lanes of nodes 1 and 2.
    lanes[0].send(br#"{"id":0,"role":"search","lat":1.2931234,"lon":103.8501234,"alt":40}"#)?;

    // Node 1 reads its lane and sends its own status on every tick. When the tick wins, the
    // pending `recv` is dropped; `recv` is cancel safe, so no message is lost.
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut step = 0;
    while step < 5 {
        tokio::select! {
            message = lanes[1].recv() => print(1, &message?),
            _ = tick.tick() => {
                step += 1;
                lanes[1].send(format!(r#"{{"id":1,"role":"search","step":{step}}}"#).as_bytes())?;
            }
        }
    }

    // Node 2 has not read yet. Once node 1's last update has arrived, its lane holds node 0's
    // status and only the newest of node 1's five updates.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(message) = tokio::time::timeout(Duration::from_millis(100), lanes[2].recv()).await
    {
        print(2, &message?);
    }

    Ok(())
}
