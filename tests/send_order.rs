//! One node's transactions finalize in the order it sent them, whether it sends them with
//! `send_transaction`, `try_send_transaction` or a mix of the two (TAS-871).
use std::time::Duration;

use tashi_vertex::{
    Context, Engine, Error, KeySecret, Message, Options, Peers, Socket, Transaction,
};

const COUNT: u32 = 500;
const TIMEOUT: Duration = Duration::from_secs(60);

fn transaction(index: u32) -> Transaction {
    let mut transaction = Transaction::allocate(4);
    transaction.copy_from_slice(&index.to_le_bytes());
    transaction
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_mixed_sends_finalizes_in_send_order() -> anyhow::Result<()> {
    // A node that is the only member of its session is its own quorum.
    let key = KeySecret::generate();
    let port = std::net::UdpSocket::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let address = format!("127.0.0.1:{port}");

    let mut peers = Peers::new()?;
    peers.insert(&address, &key.public(), Default::default())?;

    let context = Context::new()?;
    let socket = Socket::bind(&context, &address).await?;

    // A small queue, so a burst fills it and `send_transaction` has to hold transactions back.
    let mut options = Options::default();
    options.set_transaction_channel_size(4);

    let engine = Engine::start(&context, socket, options, &key, peers, false)?;

    // Every other transaction tries the queue first. A full queue hands the transaction back,
    // and it goes through `send_transaction` instead.
    let mut queue_full = 0;
    for index in 0..COUNT {
        if index % 2 == 0 {
            engine.send_transaction(transaction(index))?;
            continue;
        }
        match engine.try_send_transaction(transaction(index)) {
            Ok(()) => {}
            Err(rejected) if rejected.error == Error::TransactionQueueFull => {
                queue_full += 1;
                engine.send_transaction(rejected.transaction)?;
            }
            Err(rejected) => anyhow::bail!("try_send_transaction failed: {rejected}"),
        }
    }
    println!("{queue_full} of {} tries found the queue full", COUNT / 2);

    let mut finalized = Vec::with_capacity(COUNT as usize);
    tokio::time::timeout(TIMEOUT, async {
        while finalized.len() < COUNT as usize {
            let Some(message) = engine.recv_message().await? else {
                anyhow::bail!("the engine stopped after {} transactions", finalized.len());
            };
            if let Message::Event(event) = message {
                for data in event.transactions() {
                    finalized.push(u32::from_le_bytes(data.try_into()?));
                }
            }
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("only {} of {COUNT} finalized in time", finalized.len()))??;

    let expected: Vec<u32> = (0..COUNT).collect();
    assert_eq!(finalized, expected);

    engine.stop()?;
    Ok(())
}
