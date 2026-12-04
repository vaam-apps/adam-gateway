// OpenAI's JavaScript SDK against the gateway's legacy Chat Completions front door (docs/chat-completions.md).
//
// The route is legacy (the owner's decision of 2026-12-04): every answer carries `Deprecation` and a `successor-version` link.
// Each test makes the SDK's own call `client.chat.completions.create` and checks the fields that matter. The gateway and the fake
// upstream are started by tools/ci/conformance.sh, which sets GATEWAY_URL and UPSTREAM_URL.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { describe, it } from 'node:test';

import OpenAI from 'openai';

const GATEWAY = process.env.GATEWAY_URL;
assert.ok(GATEWAY, 'GATEWAY_URL is set by tools/ci/conformance.sh');
const BASE_URL = `${GATEWAY}/openai/v1`;
const ANSWER = 'Hello from the fake upstream.';

// A Responses upstream and a Chat Completions upstream; the second also has a tool-calling and a reasoning script.
const PASSED = 'resp-fast';
const CHAT = 'chat-fast';
const TOOLS = 'chat-tools';
const THINK = 'chat-think';

const DEPRECATION = '@1796342400';
const LINK = '</openai/v1/responses>; rel="successor-version"';

const WEATHER = [
  {
    type: 'function',
    function: {
      name: 'get_weather',
      description: 'The weather in a city',
      parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
    },
  },
];

const client = new OpenAI({
  baseURL: BASE_URL,
  apiKey: 'unused',
  defaultHeaders: { 'x-edge-verified': '1', 'x-account-id': `js-chat-${randomUUID().slice(0, 12)}`, 'x-edge-kind': 'conformance' },
  maxRetries: 0,
});

const assertLegacy = (headers) => {
  assert.equal(headers.get('deprecation'), DEPRECATION);
  assert.equal(headers.get('link'), LINK);
};

async function rejects(promise, status, code) {
  await assert.rejects(promise, (error) => {
    assert.ok(error instanceof OpenAI.APIError, `an APIError, got ${error}`);
    assert.equal(error.status, status);
    assert.equal(error.code, code);
    assertLegacy(error.headers);
    return true;
  });
}

describe('chat.completions.create (legacy)', () => {
  for (const model of [PASSED, CHAT]) {
    it(`answers whole on ${model}`, async () => {
      const { data, response } = await client.chat.completions
        .create({ model, messages: [{ role: 'user', content: 'Say hello.' }] })
        .withResponse();
      assertLegacy(response.headers);
      assert.equal(data.object, 'chat.completion');
      assert.equal(data.model, model);
      assert.equal(data.choices[0].message.content, ANSWER);
      assert.equal(data.choices[0].message.role, 'assistant');
      assert.equal(data.choices[0].finish_reason, 'stop');
      assert.equal(data.usage.prompt_tokens, 12);
      assert.equal(data.usage.completion_tokens, 7);
      assert.equal(data.usage.total_tokens, 19);
    });

    it(`streams on ${model}, with the usage chunk`, async () => {
      const { data: stream, response } = await client.chat.completions
        .create({
          model,
          messages: [{ role: 'user', content: 'Say hello.' }],
          stream: true,
          stream_options: { include_usage: true },
        })
        .withResponse();
      assertLegacy(response.headers);
      const chunks = [];
      for await (const chunk of stream) chunks.push(chunk);
      assert.equal(chunks[0].choices[0].delta.role, 'assistant');
      const text = chunks.map((c) => c.choices[0]?.delta?.content ?? '').join('');
      assert.equal(text, ANSWER);
      assert.deepEqual(
        chunks.map((c) => c.choices[0]?.finish_reason).filter(Boolean),
        ['stop'],
      );
      assert.deepEqual(chunks.at(-1).choices, []);
      assert.equal(chunks.at(-1).usage.prompt_tokens, 12);
      assert.equal(chunks.at(-1).usage.completion_tokens, 7);
    });
  }

  it('calls a tool, whole and streamed, and takes its result back', async () => {
    const whole = await client.chat.completions.create({
      model: TOOLS,
      messages: [{ role: 'user', content: 'Weather in Paris?' }],
      tools: WEATHER,
    });
    const choice = whole.choices[0];
    assert.equal(choice.finish_reason, 'tool_calls');
    assert.equal(choice.message.content, null);
    const call = choice.message.tool_calls[0];
    assert.deepEqual([call.id, call.type, call.function.name], ['call_fake_1', 'function', 'get_weather']);
    assert.deepEqual(JSON.parse(call.function.arguments), { city: 'Paris' });

    const stream = await client.chat.completions.create({
      model: TOOLS,
      messages: [{ role: 'user', content: 'Weather in Paris?' }],
      tools: WEATHER,
      tool_choice: { type: 'function', function: { name: 'get_weather' } },
      stream: true,
    });
    let args = '';
    let name;
    let finish;
    for await (const chunk of stream) {
      for (const piece of chunk.choices[0]?.delta?.tool_calls ?? []) {
        name ??= piece.function?.name;
        args += piece.function?.arguments ?? '';
      }
      finish = chunk.choices[0]?.finish_reason ?? finish;
    }
    assert.deepEqual([name, JSON.parse(args), finish], ['get_weather', { city: 'Paris' }, 'tool_calls']);

    // The caller runs the tool and sends the answer back, with the assistant's turn as it came.
    const again = await client.chat.completions.create({
      model: PASSED,
      messages: [
        { role: 'user', content: 'Weather in Paris?' },
        choice.message,
        { role: 'tool', tool_call_id: 'call_fake_1', content: 'sunny, 21 C' },
      ],
      tools: WEATHER,
    });
    assert.equal(again.choices[0].message.content, ANSWER);
  });

  it('returns reasoning as reasoning_content', async () => {
    const stream = await client.chat.completions.create({
      model: THINK,
      messages: [{ role: 'user', content: 'Think, then say hello.' }],
      reasoning_effort: 'low',
      stream: true,
    });
    let reasoning = '';
    for await (const chunk of stream) reasoning += chunk.choices[0]?.delta?.reasoning_content ?? '';
    assert.equal(reasoning, 'Let me think.');
  });

  it('refuses what it cannot carry, in OpenAI\'s error shape, with the legacy headers', async () => {
    const messages = [{ role: 'user', content: 'x' }];
    await rejects(client.chat.completions.create({ model: PASSED, messages, n: 2 }), 400, 'unsupported_parameter');
    await rejects(
      client.chat.completions.create({ model: PASSED, messages, previous_response_id: 'resp_1' }),
      400,
      'server_state_unsupported',
    );
    await rejects(client.chat.completions.create({ model: PASSED, messages, frobnicate: true }), 400, 'unknown_parameter');
    await rejects(client.chat.completions.create({ model: 'no-such-model', messages }), 404, 'model_not_found');
  });
});
