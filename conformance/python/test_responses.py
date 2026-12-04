"""OpenAI's Python SDK against the gateway's Responses API (docs/conformance.md).

Each test makes the SDK's own call, checks that the answer came back as the SDK's own type, and checks the fields that matter.
The gateway and the fake upstream are started by tools/ci/conformance.sh, which sets GATEWAY_URL and UPSTREAM_URL.
"""

import json
import os
import time
import unittest
import urllib.request
import uuid

import openai
from openai import OpenAI
from openai.types.responses import (
    CompactedResponse,
    Response,
    ResponseCompletedEvent,
    ResponseCreatedEvent,
    ResponseTextDeltaEvent,
)
from openai.types.responses.input_token_count_response import InputTokenCountResponse

GATEWAY = os.environ["GATEWAY_URL"]
UPSTREAM = os.environ["UPSTREAM_URL"]
BASE_URL = f"{GATEWAY}/openai/v1"
ANSWER = "Hello from the fake upstream."

# The three upstream wires: a Responses upstream that implements the optional endpoints, one that does not, and Chat Completions.
PASSED = "resp-fast"
PLAIN = "plain-fast"
CHAT = "chat-fast"


def headers_of(account):
    """The identity the edge would stamp: the SDK sends these on every call."""
    return {"x-edge-verified": "1", "x-account-id": account, "x-edge-kind": "conformance"}


def client_of(account):
    return OpenAI(base_url=BASE_URL, api_key="unused", default_headers=headers_of(account), max_retries=0)


def upstream_log():
    with urllib.request.urlopen(f"{UPSTREAM}/_log", timeout=5) as answer:
        return json.load(answer)


def wait_for(client, response_id, status, seconds=10):
    deadline = time.time() + seconds
    while time.time() < deadline:
        response = client.responses.retrieve(response_id)
        if response.status == status:
            return response
        time.sleep(0.05)
    raise AssertionError(f"{response_id} never became {status}; it is {response.status}")


class Conformance(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.account = f"py-{uuid.uuid4().hex[:12]}"
        cls.client = client_of(cls.account)
        cls.other = client_of(f"py-other-{uuid.uuid4().hex[:12]}")

    # ---- create ----

    def test_create_whole_on_every_wire(self):
        for model in (PASSED, PLAIN, CHAT):
            with self.subTest(model=model):
                response = self.client.responses.create(model=model, input="Say hello.")
                self.assertIsInstance(response, Response)
                self.assertEqual(response.object, "response")
                self.assertEqual(response.status, "completed")
                self.assertEqual(response.output_text, ANSWER)
                self.assertEqual(response.output[0].type, "message")
                self.assertEqual(response.output[0].role, "assistant")
                self.assertEqual(response.usage.input_tokens, 12)
                self.assertEqual(response.usage.output_tokens, 7)
                self.assertEqual(response.usage.total_tokens, 19)

    def test_create_streamed_on_every_wire(self):
        for model in (PASSED, PLAIN, CHAT):
            with self.subTest(model=model):
                events = list(self.client.responses.create(model=model, input="Say hello.", stream=True))
                self.assertIsInstance(events[0], ResponseCreatedEvent)
                self.assertEqual(events[0].type, "response.created")
                self.assertIsInstance(events[-1], ResponseCompletedEvent)
                deltas = [e for e in events if isinstance(e, ResponseTextDeltaEvent)]
                self.assertGreater(len(deltas), 0)
                self.assertEqual("".join(e.delta for e in deltas), ANSWER)
                numbers = [e.sequence_number for e in events]
                self.assertEqual(numbers, sorted(numbers))
                self.assertEqual(events[-1].response.status, "completed")
                self.assertEqual(events[-1].response.usage.total_tokens, 19)

    def test_the_sdk_stream_helper_collects_the_final_response(self):
        with self.client.responses.stream(model=CHAT, input="Say hello.") as stream:
            for _ in stream:
                pass
            final = stream.get_final_response()
        self.assertEqual(final.output_text, ANSWER)

    # ---- retrieve, delete, input items ----

    def test_retrieve_input_items_and_delete(self):
        for model in (PASSED, PLAIN, CHAT):
            with self.subTest(model=model):
                created = self.client.responses.create(model=model, input="Say hello.")
                got = self.client.responses.retrieve(created.id)
                self.assertIsInstance(got, Response)
                self.assertEqual(got.id, created.id)
                self.assertEqual(got.output_text, ANSWER)
                items = self.client.responses.input_items.list(created.id)
                data = list(items)
                self.assertEqual(len(data), 1)
                self.assertEqual(data[0].type, "message")
                self.assertEqual(data[0].role, "user")
                self.assertEqual(data[0].content[0].text, "Say hello.")
                # Another account finds nothing, of any of it.
                with self.assertRaises(openai.NotFoundError):
                    self.other.responses.retrieve(created.id)
                with self.assertRaises(openai.NotFoundError):
                    self.other.responses.input_items.list(created.id).data
                self.assertIsNone(self.client.responses.delete(created.id))
                with self.assertRaises(openai.NotFoundError):
                    self.client.responses.retrieve(created.id)
                with self.assertRaises(openai.NotFoundError):
                    self.client.responses.delete(created.id)

    def test_input_items_page_with_the_sdks_paging_arguments(self):
        created = self.client.responses.create(
            model=PASSED,
            input=[
                {"role": "user", "content": [{"type": "input_text", "text": "one"}]},
                {"role": "user", "content": [{"type": "input_text", "text": "two"}]},
                {"role": "user", "content": [{"type": "input_text", "text": "three"}]},
            ],
        )
        first = self.client.responses.input_items.list(created.id, limit=2, order="asc")
        self.assertEqual(len(first.data), 2)
        self.assertTrue(first.has_more)
        rest = self.client.responses.input_items.list(created.id, after=first.data[-1].id, order="asc")
        self.assertEqual([item.content[0].text for item in rest.data], ["three"])

    # ---- previous_response_id ----

    def test_previous_response_id_is_passed_or_emulated_by_wire(self):
        for model in (PASSED, PLAIN, CHAT):
            with self.subTest(model=model):
                first = self.client.responses.create(model=model, input="My name is Ada.")
                second = self.client.responses.create(model=model, input="What is my name?", previous_response_id=first.id)
                self.assertEqual(second.status, "completed")
                sent = [call for call in upstream_log() if call["path"] in ("/v1/responses", "/v1/chat/completions") and call["body"]][-1]
                if model == CHAT:
                    # Emulated: the history is in the messages and no id is sent.
                    texts = json.dumps(sent["body"]["messages"])
                    self.assertIn("My name is Ada.", texts)
                    self.assertIn(ANSWER, texts)
                else:
                    # The same Responses provider kept the response: its id goes through (PASSED, PLAIN are two
                    # providers: each keeps what it answered).
                    self.assertEqual(sent["body"].get("previous_response_id"), first.id)
                self.client.responses.delete(first.id)
                self.client.responses.delete(second.id)
        with self.assertRaises(openai.NotFoundError):
            self.client.responses.create(model=CHAT, input="x", previous_response_id="resp_does_not_exist")

    # ---- input tokens and compact ----

    def test_input_tokens_count(self):
        passed = self.client.responses.input_tokens.count(model=PASSED, input="How many tokens is this?")
        self.assertIsInstance(passed, InputTokenCountResponse)
        self.assertEqual(passed.object, "response.input_tokens")
        # The Responses upstream that lists `input_tokens` counted: its answer is the fake's 42.
        self.assertEqual(passed.input_tokens, 42)
        for model in (PLAIN, CHAT):
            with self.subTest(model=model):
                counted = self.client.responses.input_tokens.count(model=model, input="How many tokens is this?")
                self.assertIsInstance(counted, InputTokenCountResponse)
                # Counted by the gateway with the model's tokenizer, not by the upstream.
                self.assertGreater(counted.input_tokens, 0)
                self.assertNotEqual(counted.input_tokens, 42)

    def test_compact_passed_and_emulated(self):
        passed = self.client.responses.compact(model=PASSED, input="A long conversation to compact.")
        self.assertIsInstance(passed, CompactedResponse)
        self.assertEqual(passed.object, "response.compaction")
        self.assertEqual(passed.output[0].type, "compaction")
        self.assertEqual(passed.output[0].encrypted_content, "fake-upstream-blob")
        emulated = self.client.responses.compact(model=PLAIN, input="A long conversation to compact.")
        self.assertIsInstance(emulated, CompactedResponse)
        self.assertEqual(emulated.output[-1].type, "compaction")
        self.assertTrue(emulated.output[-1].encrypted_content.startswith("agc1."))
        self.assertGreater(emulated.usage.total_tokens, 0)
        # The emulated item goes back into a create, where the gateway turns it into the summary.
        again = self.client.responses.create(model=PLAIN, input=[*[o.model_dump() for o in emulated.output], {"role": "user", "content": "Go on."}])
        self.assertEqual(again.status, "completed")

    # ---- background, cancel, stream ----

    def test_background_create_then_retrieve(self):
        for model in (PASSED, CHAT):
            with self.subTest(model=model):
                queued = self.client.responses.create(model=model, input="Say hello.", background=True)
                self.assertIsInstance(queued, Response)
                self.assertEqual(queued.status, "queued")
                self.assertTrue(queued.background)
                done = wait_for(self.client, queued.id, "completed")
                self.assertEqual(done.id, queued.id)
                self.assertEqual(done.output_text, ANSWER)
                self.assertEqual(done.usage.total_tokens, 19)

    def test_background_events_are_replayed_from_a_sequence_number(self):
        queued = self.client.responses.create(model=PASSED, input="Say hello.", background=True)
        wait_for(self.client, queued.id, "completed")
        events = list(self.client.responses.retrieve(queued.id, stream=True))
        self.assertEqual(events[0].type, "response.created")
        self.assertIsInstance(events[-1], ResponseCompletedEvent)
        self.assertEqual(events[-1].response.id, queued.id)
        later = list(self.client.responses.retrieve(queued.id, stream=True, starting_after=events[1].sequence_number))
        self.assertEqual(len(later), len(events) - 2)
        self.assertEqual(later[-1].type, "response.completed")

    def test_background_stream_follows_a_running_response(self):
        queued = self.client.responses.create(model="resp-slow", input="Say hello slowly.", background=True)
        events = list(self.client.responses.retrieve(queued.id, stream=True))
        self.assertEqual(events[-1].type, "response.completed")
        self.assertGreater(len([e for e in events if e.type == "response.output_text.delta"]), 5)

    def test_cancel_a_running_background_response(self):
        for model in ("resp-slow", "chat-slow"):
            with self.subTest(model=model):
                queued = self.client.responses.create(model=model, input="Say hello slowly.", background=True)
                wait_for(self.client, queued.id, "in_progress")
                cancelled = self.client.responses.cancel(queued.id)
                self.assertIsInstance(cancelled, Response)
                self.assertEqual(cancelled.id, queued.id)
                self.assertEqual(cancelled.status, "cancelled")
                self.assertEqual(self.client.responses.retrieve(queued.id).status, "cancelled")
                # Cancelling a finished response answers it unchanged.
                self.assertEqual(self.client.responses.cancel(queued.id).status, "cancelled")
                with self.assertRaises(openai.NotFoundError):
                    self.other.responses.cancel(queued.id)

    def test_cancel_refuses_a_response_that_is_not_a_background_one(self):
        plain = self.client.responses.create(model=PASSED, input="Say hello.")
        with self.assertRaises(openai.BadRequestError) as caught:
            self.client.responses.cancel(plain.id)
        self.assertEqual(caught.exception.code, "not_background")

    # ---- WebSocket mode ----

    def test_websocket_mode_with_the_sdks_own_client(self):
        with self.client.responses.connect(extra_headers=headers_of(self.account)) as connection:
            connection.response.create(model=PASSED, input="Say hello.")
            types = []
            for event in connection:
                types.append(event.type)
                if event.type == "response.completed":
                    self.assertEqual(event.response.status, "completed")
                    self.assertEqual(event.response.usage.total_tokens, 19)
                    break
            self.assertEqual(types[0], "response.created")
            self.assertIn("response.output_text.delta", types)
            # The same socket runs a second response, on a translated upstream.
            connection.response.create(model=CHAT, input="Say hello.")
            for event in connection:
                if event.type == "response.completed":
                    break

    def test_websocket_mode_refuses_background(self):
        with self.client.responses.connect(extra_headers=headers_of(self.account)) as connection:
            connection.response.create(model=PASSED, input="Say hello.", background=True)
            event = connection.recv()
            self.assertEqual(event.type, "error")
            self.assertEqual(event.error.code, "background_not_supported")


if __name__ == "__main__":
    unittest.main()
