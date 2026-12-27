"""Exercise partial account reads through MCP with the real pool and offline clients."""

import pytest
from telethon.errors import FloodWaitError

from tests.test_batch_tools import _make_dialog, _make_msg, _make_user
from tests.test_tools import FakeTelegramClient, call_json, make_env
from tg_mcp.clients import ClientPool


@pytest.fixture
def accounts(tmp_path):
    server, ctx, _ = make_env(tmp_path, account_labels=("main", "work"), exposed_spec="read-only")
    ctx.pool = ClientPool(ctx.config)
    peer = _make_user(101, "Maya")
    for label in ("main", "work"):
        rt = ctx.pool.get_runtime(label)
        rt.client = FakeTelegramClient()
        rt.connected = rt.authorized = True
        message = _make_msg(42, peer.id, "budget", sender=peer)
        message.chat = peer
        rt.client.dialogs = [_make_dialog(peer, last_msg=message)]
        rt.client.messages_by_chat[peer.id] = [message]
        ctx.pool.warm_peer(label, peer)
    ctx.pool.get_runtime("work").error = "private connection details"
    try:
        yield server, ctx.pool
    finally:
        ctx.mirror.close()


@pytest.mark.parametrize(
    ("name", "args", "key"),
    [
        ("chats", {}, "chats"),
        ("messages", {"chat": 101}, "messages"),
        ("search", {"query": "budget"}, "results"),
    ],
)
async def test_partial_and_unavailable_accounts(accounts, name, args, key):
    server, pool = accounts
    query = dict(args, account="all")
    partial = await call_json(server, name, query)
    assert partial["ok"] and [row["account"] for row in partial["data"][key]] == ["main"]
    assert partial["meta"]["account_errors"] == {"work": "ACCOUNT_UNAVAILABLE"}
    assert partial["meta"]["truncated"]
    assert "private connection details" not in str(partial)
    assert not pool.get_runtime("work").client.calls

    pool.get_runtime("main").connected = False
    failed = await call_json(server, name, query)
    assert not failed["ok"] and failed["error"]["code"] == "ACCOUNT_UNAVAILABLE"

    pool.get_runtime("main").connected = True
    pool.get_runtime("work").error = None
    complete = await call_json(server, name, dict(args, account="*"))
    assert sorted(row["account"] for row in complete["data"][key]) == ["main", "work"]
    assert not complete["meta"]["truncated"]
    assert "account_errors" not in complete["meta"]


async def test_search_resumes_initially_unavailable_account_only(accounts):
    server, pool = accounts
    query = {"account": "all", "query": "budget"}
    first = await call_json(server, "search", query)
    query["cursor"] = first["meta"]["next_cursor"]
    assert (await call_json(server, "search", query))["error"]["code"] == "ACCOUNT_UNAVAILABLE"

    pool.get_runtime("main").connected = False
    pool.get_runtime("work").error = None
    last = await call_json(server, "search", query)
    assert [row["account"] for row in last["data"]["results"]] == ["work"]
    assert not last["meta"]["truncated"]
    assert "account_errors" not in last["meta"] and "next_cursor" not in last["meta"]


@pytest.mark.parametrize("select", [None, ["messages"]])
@pytest.mark.parametrize("for_each", [False, True])
async def test_batch_keeps_partial_history_retry_delay(accounts, monkeypatch, select, for_each):
    server, pool = accounts
    work = pool.get_runtime("work")
    work.error = None

    def flood_wait(*args, **kwargs):
        raise FloodWaitError(request=None, capture=37)

    monkeypatch.setattr(work.client, "iter_messages", flood_wait)
    steps = []
    read = {"id": "read", "tool": "messages", "args": {"account": "all", "chat": 101}}
    if select:
        read["select"] = select
    if for_each:
        steps.append({"id": "source", "tool": "sql", "args": {"sql": "SELECT 101"}})
        read["for_each"] = "$source.rows"
        read["args"]["chat"] = "$item[0]"
    steps.extend([read, {"id": "next", "tool": "sql", "args": {"sql": "SELECT 1"}}])

    response = await call_json(server, "batch", {"steps": steps})
    assert response["ok"] and response["meta"]["truncated"]
    results = response["data"]["results"]
    item = results["read"][0] if for_each else results["read"]
    assert [row["account"] for row in item["messages"]] == ["main"]
    assert item["account_errors"] == {"work": "FLOOD_WAIT"}
    assert item["retry_after_sec"] == 37
    assert results["next"]["rows"] == [[1]]
    assert "stopped_reason" not in response["meta"]
