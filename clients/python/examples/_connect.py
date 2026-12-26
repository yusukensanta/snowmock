"""The connection the examples share: a snowmock server on this machine."""

import os

import snowflake.connector


def connect():
    """Connects to snowmock, which accepts any user and password."""
    user = os.environ.get("SNOWMOCK_USER", "me")
    conn = snowflake.connector.connect(
        account="snowmock",
        user=user,
        password=os.environ.get("SNOWMOCK_PASSWORD", user),
        host=os.environ.get("SNOWMOCK_HOST", "127.0.0.1"),
        port=int(os.environ.get("SNOWMOCK_PORT", "8080")),
        protocol="http",
    )
    cur = conn.cursor()
    cur.execute("CREATE DATABASE IF NOT EXISTS demo")
    cur.execute("USE SCHEMA demo.public")
    return conn
