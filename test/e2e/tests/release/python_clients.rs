//! The Python libraries that have broken before. They are what is under test, so this one drives a
//! Python program.

use std::time::Duration;

use anyhow::Result;
use duckflight_e2e::{Loaded, auth, process, root};

use crate::regressions::key_tables;

const Q20_TABLES: &str = "
    create table supplier (
        s_suppkey integer primary key,
        s_name varchar not null,
        s_address varchar not null,
        s_nationkey integer
    );
    create table nation (n_nationkey integer primary key, n_name varchar);
    create table part (p_partkey integer primary key, p_name varchar);
    create table partsupp (ps_partkey integer, ps_suppkey integer, ps_availqty integer);
    create table lineitem (
        l_partkey integer, l_suppkey integer, l_quantity decimal(15, 2), l_shipdate date
    );
    insert into supplier values (1, 'Supplier One', 'Address One', 1);
    insert into nation values (1, 'CANADA');
    insert into part values (1, 'forest green');
    insert into partsupp values (1, 1, 100);
    insert into lineitem values (1, 1, 10, date '1994-02-01');";

#[tokio::test(flavor = "multi_thread")]
async fn python_sqlalchemy_and_adbc() -> Result<()> {
    let mut loaded = Loaded::start()?;
    key_tables(&mut loaded.host)?;
    loaded.host.script(Q20_TABLES)?;
    let password = auth::secret();
    let config = loaded.file("auth.toml", &auth::user("python", &password))?;
    let pg_address = loaded.serve("pgwire", &config)?;
    let flight_address = loaded.serve("flight", &config)?;
    let mut command = process::command("uv", &["run", "--script"]);
    command
        .arg(root().join("test/python_clients.py"))
        .args([&pg_address, &flight_address])
        .env("DUCKFLIGHT_PASSWORD", &password);
    print!(
        "{}",
        process::run(command, "", Duration::from_secs(300)).await?
    );
    loaded.stop("pgwire", &pg_address)?;
    loaded.stop("flight", &flight_address)
}
