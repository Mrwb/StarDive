"""Ordering, failure and revocation while a live memory queue is busy."""

import asyncio
import threading
from contextlib import asynccontextmanager

import pytest

from test_live_write_latency import _agent


@pytest.fixture(autouse=True)
def synthetic_key(monkeypatch):
    monkeypatch.setenv("STARDIVE_MEMORY_KEY", "offline-vfs-ordering-fixture")


@asynccontextmanager
async def live(tmp_path):
    agent = _agent(tmp_path)
    await agent.start()
    try:
        async with asyncio.timeout(6):
            yield agent
    finally:
        await agent.close()


def blocker():
    entered = asyncio.Event()
    release = threading.Event()
    loop = asyncio.get_running_loop()

    def hold():
        loop.call_soon_threadsafe(entered.set)
        assert release.wait(8)

    return hold, entered, release


def test_read_observes_its_fifo_position_and_uses_the_private_writer(tmp_path):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            workers = []

            def pause():
                workers.append(threading.current_thread())
                hold()

            def read():
                workers.append(threading.current_thread())
                return ctx.vfs_read("notes.md")

            try:
                before = agent.stats["async_writes_completed"]
                ctx.queue_note("first-item")
                ctx._enqueue_write(None, pause)
                await entered.wait()
                req = asyncio.create_task(agent._run_vfs_op(read, is_write=False, generation=ctx.generation))
                await asyncio.sleep(0)
                ctx.queue_note("later-item")
            finally:
                release.set()
            result = await req
            await ctx.writes.join()
            assert result["ok"] and "first-item" in result["content"]
            assert "later-item" not in result["content"]
            assert "later-item" in ctx.store.read_file(ctx._prefix + "vfs/notes.md")
            assert len(workers) == 2 and workers[0] is workers[1] is not threading.current_thread()
            assert agent.stats["async_writes_completed"] - before == 3
            assert not agent.stats["write_failures"]

    asyncio.run(run())


@pytest.mark.parametrize("explicit_generation", [False, True])
def test_completed_read_is_discarded_after_revoke_even_if_reenabled(tmp_path, explicit_generation):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            ctx.queue_note("old-workspace")
            await ctx.writes.join()

            def read():
                result = ctx.vfs_read("notes.md")
                assert "old-workspace" in result["content"]
                hold()
                return result

            rev = ctx.generation if explicit_generation else None
            task = asyncio.create_task(agent._run_vfs_op(read, is_write=False, generation=rev))
            try:
                await entered.wait()
                ctx.revoke_all(writer_active=True, disable_disk=True)
                ctx.enable_persistence()
            finally:
                release.set()
            result = await task
            await ctx.writes.join()
            assert result == {"ok": False, "error": "memory_disabled"}
            assert not ctx._pending_vfs_futures
            assert ctx.store.read_file(ctx._prefix + "vfs/notes.md") is None

    asyncio.run(run())


@pytest.mark.parametrize("is_write", [False, True])
def test_pending_clear_prevents_vfs_operations(tmp_path, is_write):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            seen = []

            def op():
                seen.append(True)
                return ({"ok": True}, None) if is_write else {"ok": True}

            ctx._purge_on_exit_prefix = ""
            try:
                assert await agent._run_vfs_op(op, is_write=is_write, generation=ctx.generation) == {
                    "ok": False,
                    "error": "memory_disabled",
                }
                assert not seen
            finally:
                ctx._purge_on_exit_prefix = None

    asyncio.run(run())


@pytest.mark.parametrize("is_write", [False, True])
def test_vfs_worker_error_settles_request_without_stranding_the_queue(tmp_path, is_write):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            loop = asyncio.get_running_loop()
            attempted = asyncio.Event()

            def fail():
                loop.call_soon_threadsafe(attempted.set)
                raise OSError("temporary storage unavailable")

            task = asyncio.create_task(agent._run_vfs_op(fail, is_write=is_write, generation=ctx.generation))
            try:
                await attempted.wait()
                await ctx.writes.join()
                if is_write:
                    assert all(f.done() for f in ctx._pending_vfs_futures)
                assert await task == {"ok": False, "error": "store_error"}
                ctx.queue_note("recovered")
                await ctx.writes.join()
                assert "recovered" in ctx.store.read_file(ctx._prefix + "vfs/notes.md")
                assert not ctx._pending_vfs_futures
                assert agent.stats["write_failures"] == int(is_write)
            finally:
                if not task.done():
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)

    asyncio.run(run())


def test_notes_patch_keeps_every_fitting_note_from_a_25_frame_backlog(tmp_path):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            path = ctx._prefix + "vfs/notes.md"

            def patch_notes():
                result = ctx.store.patch_file(
                    "notes.md", old="", new="anchor", prefix=ctx._prefix, create_if_missing=True
                )
                hold()
                return result, ctx.store.read_file(path)

            try:
                task = asyncio.create_task(agent._run_vfs_op(patch_notes, is_write=True, generation=ctx.generation))
                await entered.wait()
                for i in range(25):
                    ctx.queue_note(f"later-{i:02d}")
            finally:
                release.set()
            assert (await task)["ok"]
            await ctx.writes.join()
            persisted = ctx.store.read_file(path)
            assert len(persisted.splitlines()) == 26 and len(persisted) < 1200
            assert ctx._live_notes.strip() == persisted
            assert ctx.state_revision() == 26

    asyncio.run(run())


def test_cancel_after_db_change_still_updates_live_notes(tmp_path):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            path = ctx._prefix + "vfs/notes.md"

            def patch_notes():
                result = ctx.store.patch_file(
                    "notes.md", old="", new="committed", prefix=ctx._prefix, create_if_missing=True
                )
                hold()
                return result, ctx.store.read_file(path)

            try:
                task = asyncio.create_task(agent._run_vfs_op(patch_notes, is_write=True, generation=None))
                await entered.wait()
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
                ctx.queue_note("queued-after-cancel")
            finally:
                release.set()
            await ctx.writes.join()
            assert ctx._live_notes.strip() == ctx.store.read_file(path)
            assert "committed" in ctx._live_notes and "queued-after-cancel" in ctx._live_notes
            assert not ctx._pending_vfs_futures and not ctx._pending_edits

    asyncio.run(run())


def test_cancelled_read_in_front_of_a_write_does_not_run(tmp_path):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            attempts = []

            def read():
                attempts.append(True)
                return {"ok": True}

            ctx._enqueue_write(None, hold)
            try:
                await entered.wait()
                requesting = asyncio.create_task(agent._run_vfs_op(read, is_write=False, generation=None))
                await asyncio.sleep(0)
                assert len(ctx._pending_vfs_futures) == 1
                requesting.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await requesting
                ctx.queue_note("after-cancel")
            finally:
                release.set()
            await ctx.writes.join()
            assert attempts == []
            assert "after-cancel" in ctx.store.read_file(ctx._prefix + "vfs/notes.md")
            assert not agent.stats["write_failures"] and not ctx._pending_vfs_futures

    asyncio.run(run())


def test_vfs_read_is_not_stuck_behind_shared_pool_saturation(tmp_path):
    from concurrent.futures import ThreadPoolExecutor

    async def run():
        async with live(tmp_path) as agent:
            loop = asyncio.get_running_loop()
            loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
            hold, entered, release = blocker()
            busy = loop.run_in_executor(None, hold)
            try:
                await entered.wait()
                agent.context.queue_note("durable")
                result = await agent._run_vfs_op(
                    lambda: agent.context.vfs_read("notes.md"), is_write=False, generation=None
                )
                assert result["ok"] and "durable" in result["content"]
                assert not busy.done()
            finally:
                release.set()
                await busy

    asyncio.run(run())


def test_overlapping_notes_patches_keep_only_their_own_later_notes(tmp_path):
    async def run():
        async with live(tmp_path) as agent:
            ctx = agent.context
            hold, entered, release = blocker()
            path = ctx._prefix + "vfs/notes.md"

            def patch(old, new):
                result = ctx.store.patch_file("notes.md", old=old, new=new, prefix=ctx._prefix, create_if_missing=True)
                return result, ctx.store.read_file(path)

            ctx._enqueue_write(None, hold)
            try:
                await entered.wait()
                first = asyncio.create_task(
                    agent._run_vfs_op(lambda: patch("", "alpha"), is_write=True, generation=None)
                )
                await asyncio.sleep(0)
                ctx.queue_note("one")
                second = asyncio.create_task(
                    agent._run_vfs_op(lambda: patch("alpha", "beta"), is_write=True, generation=None)
                )
                await asyncio.sleep(0)
                ctx.queue_note("two")
            finally:
                release.set()
            assert (await first)["ok"] and (await second)["ok"]
            await ctx.writes.join()
            assert ctx._live_notes.strip() == ctx.store.read_file(path)
            assert ctx._live_notes.strip().splitlines() == ["beta", "[step 0] one", "[step 0] two"]
            assert not ctx._pending_edits and not ctx._pending_vfs_futures

    asyncio.run(run())
