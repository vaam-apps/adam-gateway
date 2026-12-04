// OpenAI's JavaScript SDK against the gateway's Responses API (docs/conformance.md).
//
// Each test makes the SDK's own call and checks the fields that matter. The gateway and the fake upstream are started by
// tools/ci/conformance.sh, which sets GATEWAY_URL and UPSTREAM_URL.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { describe, it } from 'node:test';

import OpenAI from 'openai';
import { ResponsesWS } from 'openai/resources/responses/ws';

const GATEWAY = process.env.GATEWAY_URL;
const UPSTREAM = process.env.UPSTREAM_URL;
assert.ok(GATEWAY && UPSTREAM, 'GATEWAY_URL and UPSTREAM_URL are set by tools/ci/conformance.sh');
const BASE_URL = `${GATEWAY}/openai/v1`;
const ANSWER = 'Hello from the fake upstream.';

// The three upstream wires: a Responses upstream that implements the optional endpoints, one that does not, and Chat Completions.
const PASSED = 'resp-fast';
const PLAIN = 'plain-fast';
const CHAT = 'chat-fast';

const headersOf = (account) => ({ 'x-edge-verified': '1', 'x-account-id': account, 'x-edge-kind': 'conformance' });
const clientOf = (account) =>
  new OpenAI({ baseURL: BASE_URL, apiKey: 'unused', defaultHeaders: headersOf(account), maxRetries: 0 });

const account = `js-${randomUUID().slice(0, 12)}`;
const client = clientOf(account);
const other = clientOf(`js-other-${randomUUID().slice(0, 12)}`);

const upstreamLog = async () => (await fetch(`${UPSTREAM}/_log`)).json();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(id, status, seconds = 10) {
  const deadline = Date.now() + seconds * 1000;
  let response;
  while (Date.now() < deadline) {
    response = await client.responses.retrieve(id);
    if (response.status === status) return response;
    await sleep(50);
  }
  assert.fail(`${id} never became ${status}; it is ${response?.status}`);
}

const outputText = (response) =>
  response.output.flatMap((item) => item.content ?? []).filter((part) => part.type === 'output_text').map((part) => part.text).join('');

async function rejects(promise, status, code) {
  await assert.rejects(promise, (error) => {
    assert.ok(error instanceof OpenAI.APIError, `an APIError, got ${error}`);
    assert.equal(error.status, status);
    if (code) assert.equal(error.code, code);
    return true;
  });
}

describe('responses.create', () => {
  for (const model of [PASSED, PLAIN, CHAT]) {
    it(`answers whole on ${model}`, async () => {
      const response = await client.responses.create({ model, input: 'Say hello.' });
      assert.equal(response.object, 'response');
      assert.equal(response.status, 'completed');
      assert.equal(outputText(response), ANSWER);
      assert.equal(response.output[0].type, 'message');
      assert.equal(response.output[0].role, 'assistant');
      assert.equal(response.usage.input_tokens, 12);
      assert.equal(response.usage.output_tokens, 7);
      assert.equal(response.usage.total_tokens, 19);
    });

    it(`streams on ${model}`, async () => {
      const stream = await client.responses.create({ model, input: 'Say hello.', stream: true });
      const events = [];
      for await (const event of stream) events.push(event);
      assert.equal(events[0].type, 'response.created');
      assert.equal(events.at(-1).type, 'response.completed');
      const deltas = events.filter((event) => event.type === 'response.output_text.delta');
      assert.ok(deltas.length > 0);
      assert.equal(deltas.map((event) => event.delta).join(''), ANSWER);
      const numbers = events.map((event) => event.sequence_number);
      assert.deepEqual(numbers, [...numbers].sort((a, b) => a - b));
      assert.equal(events.at(-1).response.status, 'completed');
      assert.equal(events.at(-1).response.usage.total_tokens, 19);
    });
  }
});

describe('retrieve, input items and delete', () => {
  for (const model of [PASSED, PLAIN, CHAT]) {
    it(`work on ${model}`, async () => {
      const created = await client.responses.create({ model, input: 'Say hello.' });
      const got = await client.responses.retrieve(created.id);
      assert.equal(got.id, created.id);
      assert.equal(outputText(got), ANSWER);
      const items = await client.responses.inputItems.list(created.id);
      assert.equal(items.data.length, 1);
      assert.equal(items.data[0].type, 'message');
      assert.equal(items.data[0].role, 'user');
      assert.equal(items.data[0].content[0].text, 'Say hello.');
      // Another account finds nothing, of any of it.
      await rejects(other.responses.retrieve(created.id), 404, 'response_not_found');
      await rejects(other.responses.inputItems.list(created.id), 404, 'response_not_found');
      await client.responses.delete(created.id);
      await rejects(client.responses.retrieve(created.id), 404, 'response_not_found');
      await rejects(client.responses.delete(created.id), 404, 'response_not_found');
    });
  }

  it('pages the input items with the SDK arguments', async () => {
    const text = (value) => ({ role: 'user', content: [{ type: 'input_text', text: value }] });
    const created = await client.responses.create({ model: PASSED, input: [text('one'), text('two'), text('three')] });
    const first = await client.responses.inputItems.list(created.id, { limit: 2, order: 'asc' });
    assert.equal(first.data.length, 2);
    assert.equal(first.has_more, true);
    const rest = await client.responses.inputItems.list(created.id, { after: first.data.at(-1).id, order: 'asc' });
    assert.deepEqual(rest.data.map((item) => item.content[0].text), ['three']);
  });
});

describe('previous_response_id', () => {
  for (const model of [PASSED, PLAIN, CHAT]) {
    it(`is passed or emulated on ${model}`, async () => {
      const first = await client.responses.create({ model, input: 'My name is Ada.' });
      const second = await client.responses.create({ model, input: 'What is my name?', previous_response_id: first.id });
      assert.equal(second.status, 'completed');
      const calls = (await upstreamLog()).filter((call) => ['/v1/responses', '/v1/chat/completions'].includes(call.path) && call.body);
      const sent = calls.at(-1);
      if (model === CHAT) {
        // Emulated: the history is in the messages and no id is sent.
        const texts = JSON.stringify(sent.body.messages);
        assert.ok(texts.includes('My name is Ada.'));
        assert.ok(texts.includes(ANSWER));
      } else {
        // The same Responses provider kept the response, so its id goes through.
        assert.equal(sent.body.previous_response_id, first.id);
      }
      await client.responses.delete(first.id);
      await client.responses.delete(second.id);
    });
  }

  it('refuses an id the account does not have', async () => {
    await rejects(client.responses.create({ model: CHAT, input: 'x', previous_response_id: 'resp_does_not_exist' }), 404, 'response_not_found');
  });
});

describe('input tokens and compact', () => {
  it('counts input tokens, passed or by the gateway', async () => {
    const passed = await client.responses.inputTokens.count({ model: PASSED, input: 'How many tokens is this?' });
    assert.equal(passed.object, 'response.input_tokens');
    assert.equal(passed.input_tokens, 42);
    for (const model of [PLAIN, CHAT]) {
      const counted = await client.responses.inputTokens.count({ model, input: 'How many tokens is this?' });
      assert.equal(counted.object, 'response.input_tokens');
      assert.ok(counted.input_tokens > 0);
      assert.notEqual(counted.input_tokens, 42);
    }
  });

  it('compacts, passed or emulated', async () => {
    const passed = await client.responses.compact({ model: PASSED, input: 'A long conversation to compact.' });
    assert.equal(passed.object, 'response.compaction');
    assert.equal(passed.output[0].type, 'compaction');
    assert.equal(passed.output[0].encrypted_content, 'fake-upstream-blob');
    const emulated = await client.responses.compact({ model: PLAIN, input: 'A long conversation to compact.' });
    assert.equal(emulated.object, 'response.compaction');
    assert.equal(emulated.output.at(-1).type, 'compaction');
    assert.ok(emulated.output.at(-1).encrypted_content.startsWith('agc1.'));
    assert.ok(emulated.usage.total_tokens > 0);
    // The emulated item goes back into a create, where the gateway turns it into the summary.
    const again = await client.responses.create({ model: PLAIN, input: [...emulated.output, { role: 'user', content: 'Go on.' }] });
    assert.equal(again.status, 'completed');
  });
});

describe('background', () => {
  for (const model of [PASSED, CHAT]) {
    it(`creates, then retrieves on ${model}`, async () => {
      const queued = await client.responses.create({ model, input: 'Say hello.', background: true });
      assert.equal(queued.status, 'queued');
      assert.equal(queued.background, true);
      const done = await waitFor(queued.id, 'completed');
      assert.equal(done.id, queued.id);
      assert.equal(outputText(done), ANSWER);
      assert.equal(done.usage.total_tokens, 19);
    });
  }

  it('replays the events from a sequence number', async () => {
    const queued = await client.responses.create({ model: PASSED, input: 'Say hello.', background: true });
    await waitFor(queued.id, 'completed');
    const events = [];
    for await (const event of await client.responses.retrieve(queued.id, { stream: true })) events.push(event);
    assert.equal(events[0].type, 'response.created');
    assert.equal(events.at(-1).type, 'response.completed');
    assert.equal(events.at(-1).response.id, queued.id);
    const later = [];
    for await (const event of await client.responses.retrieve(queued.id, { stream: true, starting_after: events[1].sequence_number })) later.push(event);
    assert.equal(later.length, events.length - 2);
    assert.equal(later.at(-1).type, 'response.completed');
  });

  it('follows a running response to its end', async () => {
    const queued = await client.responses.create({ model: 'resp-slow', input: 'Say hello slowly.', background: true });
    const events = [];
    for await (const event of await client.responses.retrieve(queued.id, { stream: true })) events.push(event);
    assert.equal(events.at(-1).type, 'response.completed');
    assert.ok(events.filter((event) => event.type === 'response.output_text.delta').length > 5);
  });

  for (const model of ['resp-slow', 'chat-slow']) {
    it(`cancels a running response on ${model}`, async () => {
      const queued = await client.responses.create({ model, input: 'Say hello slowly.', background: true });
      await waitFor(queued.id, 'in_progress');
      const cancelled = await client.responses.cancel(queued.id);
      assert.equal(cancelled.id, queued.id);
      assert.equal(cancelled.status, 'cancelled');
      assert.equal((await client.responses.retrieve(queued.id)).status, 'cancelled');
      // Cancelling a finished response answers it unchanged.
      assert.equal((await client.responses.cancel(queued.id)).status, 'cancelled');
      await rejects(other.responses.cancel(queued.id), 404, 'response_not_found');
    });
  }

  it('refuses to cancel a response that is not a background one', async () => {
    const plain = await client.responses.create({ model: PASSED, input: 'Say hello.' });
    await rejects(client.responses.cancel(plain.id), 400, 'not_background');
  });
});

describe('WebSocket mode', () => {
  const connect = () =>
    new Promise((resolve, reject) => {
      const socket = new ResponsesWS(client, { headers: headersOf(account) });
      socket.on('error', reject);
      socket.socket.on('open', () => resolve(socket));
    });

  const until = (socket, type) =>
    new Promise((resolve, reject) => {
      const seen = [];
      socket.on('event', (event) => {
        seen.push(event);
        if (event.type === type) resolve(seen);
      });
      socket.on('error', reject);
    });

  it('runs two responses on one socket, with the SDK client', async () => {
    const socket = await connect();
    try {
      const first = until(socket, 'response.completed');
      socket.send({ type: 'response.create', model: PASSED, input: 'Say hello.' });
      const events = await first;
      assert.equal(events[0].type, 'response.created');
      assert.ok(events.some((event) => event.type === 'response.output_text.delta'));
      assert.equal(events.at(-1).response.status, 'completed');
      assert.equal(events.at(-1).response.usage.total_tokens, 19);
      const second = until(socket, 'response.completed');
      socket.send({ type: 'response.create', model: CHAT, input: 'Say hello.' });
      assert.equal((await second).at(-1).response.status, 'completed');
    } finally {
      socket.close();
    }
  });

  it('refuses background', async () => {
    const socket = await connect();
    try {
      const refused = new Promise((resolve) => {
        socket.on('error', (error) => resolve(error));
      });
      socket.send({ type: 'response.create', model: PASSED, input: 'Say hello.', background: true });
      const error = await refused;
      assert.equal(error.error.error.code, 'background_not_supported');
    } finally {
      socket.close();
    }
  });
});
