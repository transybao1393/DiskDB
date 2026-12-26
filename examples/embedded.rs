//! DiskDB embedded in a program, without a server.
//!
//! ```bash
//! cargo run --example embedded
//! ```
//!
//! The database is created in a temporary directory that is removed when
//! the program ends.

use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::StorageOptions;
use diskdb::Database;

#[tokio::main]
async fn main() -> diskdb::Result<()> {
    let dir = tempfile::tempdir()?;
    let options = StorageOptions {
        backup_dir: Some(dir.path().join("backups")),
        ..StorageOptions::default()
    };
    let db = Database::open_with_options(dir.path().join("db"), &options)?;
    println!("opened: {}", db.format());

    // Typed methods for the common commands.
    db.set("greeting", "hello world").await?;
    println!("greeting = {:?}", db.get("greeting").await?);
    println!("missing  = {:?}", db.get("missing").await?);
    println!("visits   = {}", db.incr("visits").await?);
    println!("visits   = {}", db.incr_by("visits", 41).await?);

    db.rpush("queue", &["first", "second", "third"]).await?;
    println!("popped   = {:?}", db.lpop("queue").await?);
    println!("queue    = {:?}", db.lrange("queue", 0, -1).await?);

    db.hset("user:1", "name", "Ada").await?;
    db.hset("user:1", "language", "Rust").await?;
    println!("user:1   = {:?}", db.hget("user:1", "name").await?);

    db.sadd("tags", &["fast", "small"]).await?;
    println!("tags has 'fast': {}", db.sismember("tags", "fast").await?);

    db.zadd("scores", 12.5, "alice").await?;
    db.zadd("scores", 7.0, "bob").await?;
    println!("scores   = {:?}", db.zrange("scores", 0, -1).await?);

    // Every other command goes through the generic methods: as a line of
    // text, or as a `Request` value, which skips the parser.
    db.execute_str("RPUSH queue fourth fifth").await?;
    println!("length   = {:?}", db.execute_str("LLEN queue").await?);
    db.execute(Request::JsonSet {
        key: "profile".to_string(),
        path: "$".to_string(),
        value: r#"{"active": true, "plan": "free"}"#.to_string(),
    })
    .await?;
    println!("profile  = {:?}", db.execute_str("JSON.GET profile $").await?);
    let id = db
        .execute(Request::XAdd {
            key: "events".to_string(),
            id: "*".to_string(),
            fields: vec![("kind".to_string(), "login".to_string())],
        })
        .await?;
    println!("event id = {:?}", id);
    assert_eq!(db.execute(Request::XLen { key: "events".to_string() }).await?, Response::Integer(1));

    // A command that fails is an `Err`, not an error reply.
    match db.incr("greeting").await {
        Err(e) => println!("INCR on text fails: {}", e),
        Ok(value) => unreachable!("INCR on text returned {}", value),
    }
    println!("types    = {:?}, {:?}", db.key_type("queue").await?, db.key_type("missing").await?);

    // Clones share the database and can be moved into other tasks.
    let worker = db.clone();
    tokio::spawn(async move { worker.incr("visits").await }).await.expect("task panicked")?;
    println!("visits   = {:?}", db.get("visits").await?);

    println!("backup written to {}", db.backup(Some("example")).await?);
    db.flush().await?;
    println!("flushed");
    Ok(())
}
