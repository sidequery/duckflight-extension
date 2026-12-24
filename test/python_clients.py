#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "adbc-driver-flightsql>=1.8,<2",
#   "adbc-driver-gizmosql==2.0.12",
#   "psycopg2-binary>=2.9,<3",
#   "pyarrow",
#   "SQLAlchemy>=2,<3",
# ]
# ///
"""Check DuckFlight through SQLAlchemy and the Python ADBC drivers.

These libraries are what is tested, so this file is Python; test/e2e starts the host and
runs it as `python_clients.py PG_ADDRESS FLIGHT_ADDRESS`.
"""

import os
import sys

import adbc_driver_flightsql.dbapi as flightsql
import adbc_driver_gizmosql.dbapi as gizmosql
from sqlalchemy import URL, Numeric, create_engine, inspect

SCHEMA = "release_regression"
TPC_H_Q20 = """
select s_name, s_address
from supplier, nation
where s_suppkey in (
    select ps_suppkey
    from partsupp
    where ps_partkey in (select p_partkey from part where p_name like 'forest%')
      and ps_availqty > (
          select 0.5 * sum(l_quantity)
          from lineitem
          where l_partkey = ps_partkey
            and l_suppkey = ps_suppkey
            and l_shipdate >= date '1994-01-01'
            and l_shipdate < date '1994-01-01' + interval '1 year'
      )
)
  and s_nationkey = n_nationkey
  and n_name = 'CANADA'
order by s_name
"""


def check_sqlalchemy_reflection(address: str, credentials: dict) -> None:
    host, port = address.rsplit(":", 1)
    url = URL.create(
        "postgresql+psycopg2",
        host=host,
        port=int(port),
        database="duckflight",
        **credentials,
    )
    inspector = inspect(create_engine(url, connect_args={"connect_timeout": 5}))
    columns = inspector.get_columns("child", schema=SCHEMA)
    amount = next(column["type"] for column in columns if column["name"] == "amount")
    assert isinstance(amount, Numeric), amount
    assert (amount.precision, amount.scale) == (12, 2), amount
    keys = {
        (
            *key["constrained_columns"],
            key["referred_schema"],
            key["referred_table"],
            *key["referred_columns"],
        )
        for key in inspector.get_foreign_keys("child", schema=SCHEMA)
    }
    assert keys == {
        ("parent_a_id", SCHEMA, "parent_a", "id"),
        ("parent_b_id", SCHEMA, "parent_b", "id"),
    }, keys


def check_adbc(driver, address: str, credentials: dict) -> None:
    with (
        driver.connect(
            f"grpc://{address}", db_kwargs=credentials, autocommit=True
        ) as connection,
        connection.cursor() as cursor,
    ):
        # The driver prepares statements before execution, which once appended LIMIT 0 to SET.
        cursor.execute("set threads=2")
        cursor.execute("select current_setting('threads')::integer as threads")
        assert cursor.fetchall() == [(2,)]

        cursor.execute(TPC_H_Q20)
        advertised = [column[0] for column in cursor.description]
        table = cursor.fetch_arrow_table()
        assert advertised == table.schema.names, (advertised, table.schema)
        assert table.to_pylist() == [
            {"s_name": "Supplier One", "s_address": "Address One"}
        ], table
        assert all(field.nullable for field in table.schema), table.schema


def main() -> None:
    _, pg_address, flight_address = sys.argv
    credentials = {
        "username": "python",
        "password": os.environ["DUCKFLIGHT_PASSWORD"],
    }
    check_sqlalchemy_reflection(pg_address, credentials)
    print("PASS SQLAlchemy numeric and multiple foreign key reflection")
    for driver in (gizmosql, flightsql):
        check_adbc(driver, flight_address, credentials)
        print(f"PASS {driver.__name__} prepared SET and TPC-H Q20 schema")


if __name__ == "__main__":
    main()
