"""OpenAI's Python SDK against the gateway's legacy Chat Completions front door (docs/chat-completions.md).

The route is legacy (the owner's decision of 2026-12-04): every answer carries `Deprecation` and a `successor-version` link. Each test
makes the SDK's own call `client.chat.completions.create`, checks that the answer came back as the SDK's own type, and checks the
fields that matter. The gateway and the fake upstream are started by tools/ci/conformance.sh, which sets GATEWAY_URL and UPSTREAM_URL.
"""

import json
import os
import unittest
import uuid

import openai
from openai import OpenAI
from openai.types.chat import ChatCompletion, ChatCompletionChunk

GATEWAY = os.environ["GATEWAY_URL"]
BASE_URL = f"{GATEWAY}/openai/v1"
ANSWER = "Hello from the fake upstream."

# A Responses upstream and a Chat Completions upstream; the second also has a tool-calling and a reasoning script.
PASSED = "resp-fast"
CHAT = "chat-fast"
TOOLS = "chat-tools"
THINK = "chat-think"

DEPRECATION = "@1796342400"
LINK = '</openai/v1/responses>; rel="successor-version"'

WEATHER = [
    {
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "The weather in a city",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
        },
    }
]


def client_of(account):
    headers = {"x-edge-verified": "1", "x-account-id": account, "x-edge-kind": "conformance"}
    return OpenAI(base_url=BASE_URL, api_key="unused", default_headers=headers, max_retries=0)


class ChatCompletionsLegacy(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.client = client_of(f"py-chat-{uuid.uuid4().hex[:12]}")

    def assert_legacy(self, headers):
        self.assertEqual(headers["deprecation"], DEPRECATION)
        self.assertEqual(headers["link"], LINK)

    def test_create_whole(self):
        for model in (PASSED, CHAT):
            with self.subTest(model=model):
                raw = self.client.chat.completions.with_raw_response.create(
                    model=model, messages=[{"role": "user", "content": "Say hello."}]
                )
                self.assert_legacy(raw.headers)
                completion = raw.parse()
                self.assertIsInstance(completion, ChatCompletion)
                self.assertEqual(completion.object, "chat.completion")
                self.assertEqual(completion.model, model)
                self.assertEqual(completion.choices[0].message.content, ANSWER)
                self.assertEqual(completion.choices[0].message.role, "assistant")
                self.assertEqual(completion.choices[0].finish_reason, "stop")
                self.assertEqual(completion.usage.prompt_tokens, 12)
                self.assertEqual(completion.usage.completion_tokens, 7)
                self.assertEqual(completion.usage.total_tokens, 19)

    def test_create_streamed_with_the_usage_chunk(self):
        for model in (PASSED, CHAT):
            with self.subTest(model=model):
                raw = self.client.chat.completions.with_raw_response.create(
                    model=model,
                    messages=[{"role": "user", "content": "Say hello."}],
                    stream=True,
                    stream_options={"include_usage": True},
                )
                self.assert_legacy(raw.headers)
                chunks = list(raw.parse())
                self.assertTrue(all(isinstance(chunk, ChatCompletionChunk) for chunk in chunks))
                text = "".join(c.choices[0].delta.content or "" for c in chunks if c.choices)
                self.assertEqual(text, ANSWER)
                self.assertEqual(chunks[0].choices[0].delta.role, "assistant")
                finishes = [c.choices[0].finish_reason for c in chunks if c.choices and c.choices[0].finish_reason]
                self.assertEqual(finishes, ["stop"])
                self.assertEqual(chunks[-1].choices, [])
                self.assertEqual(chunks[-1].usage.prompt_tokens, 12)
                self.assertEqual(chunks[-1].usage.completion_tokens, 7)

    def test_a_tool_call_whole_and_streamed_and_its_round_trip(self):
        whole = self.client.chat.completions.create(
            model=TOOLS, messages=[{"role": "user", "content": "Weather in Paris?"}], tools=WEATHER
        )
        choice = whole.choices[0]
        self.assertEqual(choice.finish_reason, "tool_calls")
        self.assertIsNone(choice.message.content)
        call = choice.message.tool_calls[0]
        self.assertEqual((call.id, call.type, call.function.name), ("call_fake_1", "function", "get_weather"))
        self.assertEqual(json.loads(call.function.arguments), {"city": "Paris"})

        stream = self.client.chat.completions.create(
            model=TOOLS,
            messages=[{"role": "user", "content": "Weather in Paris?"}],
            tools=WEATHER,
            tool_choice={"type": "function", "function": {"name": "get_weather"}},
            stream=True,
        )
        arguments, name, finish = "", None, None
        for chunk in stream:
            for call in (chunk.choices[0].delta.tool_calls or []) if chunk.choices else []:
                name = name or call.function.name
                arguments += call.function.arguments or ""
            finish = (chunk.choices[0].finish_reason if chunk.choices else None) or finish
        self.assertEqual((name, json.loads(arguments), finish), ("get_weather", {"city": "Paris"}, "tool_calls"))

        # The caller runs the tool and sends the answer back, with the assistant's turn as it came.
        again = self.client.chat.completions.create(
            model=PASSED,
            messages=[
                {"role": "user", "content": "Weather in Paris?"},
                choice.message.model_dump(exclude_none=True),
                {"role": "tool", "tool_call_id": "call_fake_1", "content": "sunny, 21 C"},
            ],
            tools=WEATHER,
        )
        self.assertEqual(again.choices[0].message.content, ANSWER)

    def test_reasoning_comes_back_as_reasoning_content(self):
        stream = self.client.chat.completions.create(
            model=THINK,
            messages=[{"role": "user", "content": "Think, then say hello."}],
            reasoning_effort="low",
            stream=True,
        )
        reasoning = ""
        for chunk in stream:
            if chunk.choices:
                reasoning += (chunk.choices[0].delta.model_extra or {}).get("reasoning_content") or ""
        self.assertEqual(reasoning, "Let me think.")

    def test_a_refusal_is_a_400_in_openais_error_shape_with_the_legacy_headers(self):
        for extra, code in (
            ({"n": 2}, "unsupported_parameter"),
            ({"previous_response_id": "resp_1"}, "server_state_unsupported"),
            ({"frobnicate": True}, "unknown_parameter"),
        ):
            with self.subTest(code=code):
                with self.assertRaises(openai.BadRequestError) as caught:
                    self.client.chat.completions.create(
                        model=PASSED, messages=[{"role": "user", "content": "x"}], extra_body=extra
                    )
                error = caught.exception
                self.assertEqual(error.status_code, 400)
                self.assertEqual(error.code, code)
                self.assert_legacy(error.response.headers)
        with self.assertRaises(openai.NotFoundError) as caught:
            self.client.chat.completions.create(model="no-such-model", messages=[{"role": "user", "content": "x"}])
        self.assertEqual(caught.exception.code, "model_not_found")
        self.assert_legacy(caught.exception.response.headers)


if __name__ == "__main__":
    unittest.main()
