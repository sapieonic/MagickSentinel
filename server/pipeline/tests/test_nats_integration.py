"""The consumer against a real NATS server with the permissions in ``deploy/nats``.

Skipped unless ``SENTINEL_PIPELINE_TEST_NATS_URL`` is set. ``tests/nats_integration.sh``
starts a throwaway server and sets it, with one password for both credentials.
"""

import asyncio
import json
import os

import pytest

from sentinel_pipeline.consumer import (
    MAX_DELIVER,
    MAX_WAITING,
    STREAM,
    SUBJECT_FINALIZE,
    ConsumerConfig,
    NatsConfigError,
    run,
)

URL = os.environ.get("SENTINEL_PIPELINE_TEST_NATS_URL")
PASSWORD = os.environ.get("SENTINEL_PIPELINE_TEST_NATS_PASSWORD", "")

pytestmark = pytest.mark.skipif(not URL, reason="see tests/nats_integration.sh")


def config(durable: str) -> ConsumerConfig:
    return ConsumerConfig(servers=URL, durable=durable, user="pipeline", password=PASSWORD)


async def connect(user: str):
    import nats

    nc = await nats.connect(URL, user=user, password=PASSWORD)
    return nc, nc.jetstream()


async def publish(*call_ids: str) -> None:
    """As the gateway, which also creates the stream."""
    nc, js = await connect("gateway")
    await js.add_stream(name=STREAM, subjects=["sentinel.call.*"])
    for call_id in call_ids:
        await js.publish(SUBJECT_FINALIZE, json.dumps({"call_id": call_id}).encode())
    await nc.close()


async def consume(durable: str, until: str) -> list[str]:
    """Run the real loop until it has handled ``until``."""
    seen, done = [], asyncio.Event()

    async def handle(payload):
        seen.append(payload["call_id"])
        if payload["call_id"] == until:
            done.set()

    loop = asyncio.create_task(run(config(durable), handle))
    waiter = asyncio.create_task(done.wait())
    await asyncio.wait({loop, waiter}, timeout=20, return_when=asyncio.FIRST_COMPLETED)
    waiter.cancel()
    if loop.done():
        loop.result()   # raises what stopped it
    await asyncio.sleep(0.2)   # for the last ack
    loop.cancel()
    await asyncio.gather(loop, return_exceptions=True)
    return seen


def test_an_upgrade_raises_the_old_limits_and_keeps_the_place_in_the_stream():
    async def scenario():
        from nats.js.api import ConsumerConfig as JsConsumerConfig
        from nats.js.api import DeliverPolicy

        await publish("done-before", "waiting")
        nc, js = await connect("pipeline")
        # What the previous version did.
        old = await js.pull_subscribe(
            SUBJECT_FINALIZE, durable="finalize-workers", stream=STREAM,
            config=JsConsumerConfig(ack_wait=300, max_deliver=4, max_ack_pending=8,
                                    deliver_policy=DeliverPolicy.ALL))
        await (await old.fetch(1))[0].ack_sync()

        assert await consume("finalize-workers", until="waiting") == ["waiting"]

        stored = (await js.consumer_info(STREAM, "finalize-workers")).config
        assert (stored.max_deliver, stored.max_ack_pending) == (MAX_DELIVER, MAX_WAITING)
        await nc.close()

    asyncio.run(scenario())


def test_a_consumer_that_cannot_be_updated_stops_the_pipeline():
    async def scenario():
        from nats.js.api import ConsumerConfig as JsConsumerConfig
        from nats.js.api import DeliverPolicy

        await publish()
        nc, js = await connect("pipeline")
        await js.pull_subscribe(SUBJECT_FINALIZE, durable="only-new", stream=STREAM,
                                config=JsConsumerConfig(deliver_policy=DeliverPolicy.NEW))
        await nc.close()
        with pytest.raises(NatsConfigError, match="deliver policy can not be updated"):
            await consume("only-new", until="never")

    asyncio.run(scenario())


def test_a_first_start_creates_the_consumer():
    async def scenario():
        await publish("first")
        assert "first" in await consume("brand-new", until="first")

    asyncio.run(scenario())
