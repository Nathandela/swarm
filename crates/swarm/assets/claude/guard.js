let config, worker, timer;
let initialized = false, revoked = false;
let activeTurn = '', externalInput = 0;
let observation = 0, revalidating = '';
let projection;
const admissions = new Map(), nativeTools = new Map(), pendingToolClosures = new Map();
let lastDrain = Promise.resolve(), completion, waitingForTools = false;
const recoveryWaiters = new Set();
const envelopePrefix = '[SWARM_MANAGER_INPUT_V1:';
const toolPrefix = 'mcp__swarm_voice__';
const managerMode = () => Boolean(config?.manager_conversation_id);
const owned = event => event.origin.kind === 'plugin' && event.origin.name.split('@')[0] === (config?.sender_name ?? 'swarm-native-input');
const reason = 'Swarm native session ended; explicitly refresh this session';
const report = ($, state = '') => $.http.fetch('http://localhost/guard', {
  method: 'POST', socketPath: config.socket_path,
  headers: { Authorization: 'Bearer ' + config.token, 'Content-Type': 'application/json' },
  body: JSON.stringify({ generation: config.generation, worker, state, observation }),
});
const runtime = ($, path, body) => $.http.fetch('http://localhost' + path, {
  method: 'POST', socketPath: config.socket_path,
  headers: { Authorization: 'Bearer ' + config.token, 'Content-Type': 'application/json' },
  body: JSON.stringify({ generation: config.generation, worker, observation, ...body }),
});
const current = async $ => !revoked && worker &&
  await $.session.id() === worker.native_session_id && !revoked;
const finishRecovery = ready => {
  for (const finish of recoveryWaiters) finish(ready);
};
const waitForRecovery = ($, signal) => new Promise(resolve => {
  const deadline = new AbortController();
  const finish = ready => {
    if (!recoveryWaiters.delete(finish)) return;
    resolve(ready);
    signal.removeEventListener('abort', abort);
    deadline.abort();
  };
  const abort = () => finish(false);
  recoveryWaiters.add(finish);
  signal.addEventListener('abort', abort, { once: true });
  if (signal.aborted) abort();
  else {
    try { $.clock.sleep(1500, { signal: deadline.signal }).then(abort, abort); }
    catch { abort(); }
  }
});
const retire = async $ => {
  revoked = true;
  finishRecovery(false);
  timer?.cancel();
  if (config && worker) await report($, 'revoked').catch(() => {});
};
const loseObservation = () => {
  observation++;
  revalidating = 'proof';
  activeTurn = '';
  finishRecovery(false);
};
// A busy host can delay a check past its deadline. Waiting is not a refusal.
const settled = async ($, path, body) => {
  for (let tries = 0; ; tries++) {
    const response = await runtime($, path, body);
    if (response.status !== 503 || tries === 20 || revoked) return response;
    await $.clock.sleep(250);
    if (!(await report($)).ok) return response;
  }
};
const observe = async ($, path, body) => {
  if (!config.native_turns || revalidating) return;
  const observed = observation;
  try {
    if ((await settled($, path, body)).ok) return;
  } catch {}
  if (managerMode()) await retire($);
  else if (!revoked && observed === observation) loseObservation();
};
const attest = async ($, path, body) => {
  try {
    const response = await settled($, path, body);
    if (!response.ok) { await retire($); return null; }
    return { value: JSON.parse(response.text) };
  } catch { await retire($); return null; }
};
// A canceled hook or lost response leaves only its exact receipt for a fresh context.
const flushReceipts = async $ => {
  if (revoked) return false;
  if (!pendingToolClosures.size && !completion) return true;
  for (const [id, call] of pendingToolClosures) {
    if (!await current($)) return false;
    const response = await runtime($, '/manager-tool-complete', { call });
    if (response.status === 503) return false;
    if (!response.ok || response.text !== 'null') { await retire($); return false; }
    pendingToolClosures.delete(id);
    nativeTools.delete(id);
  }
  if (completion) {
    for (const tool of nativeTools.values()) {
      if (tool.started && tool.turn_id === completion.turn.turn_id) return false;
    }
    if (!completion.sent) {
      if (!await current($) || !await attest($, '/turn', { turn: completion.turn })) return false;
      completion.sent = true;
    }
    if (completion.idle && activeTurn === '' && await current($)) {
      if (!await attest($, '/manager-idle', { turn_id: completion.turn.turn_id })) return false;
      completion = undefined;
    }
  }
  return true;
};
// Timer, tool and turn hooks can overlap. Never let completion pass an in-flight close.
const drainToolClosures = $ => {
  lastDrain = lastDrain.then(() => flushReceipts($)).catch(() => false);
  return lastDrain;
};
export function register(on) {
  on('command.run', async ($, event, next) => {
    if (['clear', 'resume', 'fork', 'branch', 'login', 'logout', 'exit'].includes(event.command)) await retire($);
    return next(event);
  });
  on('session.end', async ($, event, next) => { await retire($); return next(event); });
  // A separate native identity is required: Claude skips the submitting plugin's hooks.
  on('prompt.submit', async ($, event, next) => {
    const observed = observation;
    if (owned(event)) {
      if (!await current($)) { await retire($); return { drop: reason }; }
      if (observed !== observation) return { drop: 'Swarm native input proof changed' };
      if (next.signal.aborted) {
        if (managerMode()) { await retire($); return { drop: reason }; }
        loseObservation();
        return { drop: 'Swarm native prompt was canceled' };
      }
      if (revalidating) {
        if (!await waitForRecovery($, next.signal).catch(() => false)) return { drop: 'Swarm native input proof is being revalidated' };
        const same = await current($).catch(() => null);
        if (next.signal.aborted || observed !== observation || revalidating || same === null) return { drop: 'Swarm native input proof changed' };
        if (!same) { await retire($); return { drop: reason }; }
      }
    }
    const machine = managerMode() && event.text.includes(envelopePrefix);
    let admittedNonce;
    if (machine) {
      if (!owned(event) || !event.text.startsWith(envelopePrefix) || next.signal.aborted) return { drop: 'Unattested machine input envelope' };
      const proof = await attest($, '/manager-prompt', { text: event.text });
      if (next.signal.aborted) return { drop: 'Swarm native prompt was canceled' };
      if (!proof || !proof.value?.nonce || admissions.has(proof.value.nonce)) return { drop: 'Unattested or repeated machine input envelope' };
      admissions.set(proof.value.nonce, event.text);
      admittedNonce=proof.value.nonce;
    }
    if ((!owned(event) || managerMode() && !machine) && await current($) && observed === observation) {
      await observe($, '/activity', { external_input: ++externalInput });
    }
    const result=await next(event);
    if(admittedNonce && result?.drop) admissions.delete(admittedNonce);
    return result;
  }).catch((_, event, next) => {
    if (!next.called && (owned(event) || managerMode() && event.text.includes(envelopePrefix))) {
      return { drop: 'Swarm native input guard could not verify this prompt' };
    }
    return next(event);
  });
  on('session.append', async ($, event, next) => {
    const stored = await next(event);
    if (!managerMode() || event.agentId !== undefined || event.door !== 'prompt' || event.message.type !== 'user') return stored;
    projection = undefined;
    if (!owned(event)) return stored;
    if (!stored?.message?.content || stored.uuid !== event.uuid || !stored.message.content.every(block => block.type === 'text')) { await retire($); return stored; }
    const text = stored.message.content.map(block => block.text).join('\n');
    if (!text.includes(envelopePrefix) && admissions.size === 0) return stored;
    const found = [...text.matchAll(/\[SWARM_MANAGER_INPUT_V1:([a-f0-9]{64})\]/g)];
    if (found.length !== 1 || !admissions.has(found[0][1])) { await retire($); return stored; }
    const nonce = found[0][1];
    if (await attest($, '/manager-append', { native_input_id: nonce, message_id: stored.uuid, projection: text })) projection = { nonce, messageID: stored.uuid, text };
    return stored;
  });
  on('turn.step', async function* ($, event, next) {
    if (!managerMode()) return yield* next(event);
    const iterator = next(event);
    for (;;) {
      const step = await iterator.next();
      if (step.done) return step.value;
      const chunk = step.value;
      if (chunk.kind === 'tool' && chunk.name.startsWith(toolPrefix)) {
        const call = { call_id: chunk.id, turn_id: event.turnId, agent_id: event.agentId, tool_name: chunk.name.slice(toolPrefix.length) };
        const old = nativeTools.get(chunk.id);
        if (nativeTools.size >= 1024 || old && JSON.stringify(old) !== JSON.stringify(call)) await retire($);
        else if (await attest($, '/manager-tool-step', { call })) nativeTools.set(chunk.id, call);
      }
      yield chunk;
    }
  });
  on('tool.call', async ($, event, next) => {
    if (!managerMode() || !event.tool.startsWith(toolPrefix)) return next(event);
    if (!await current($) || next.signal.aborted) return { deny: 'Missing exact native manager call proof' };
    const native = nativeTools.get(event.tool_use_id);
    if (!native || native.started || completion || native.agent_id !== event.agentId || native.tool_name !== event.tool.slice(toolPrefix.length)) return { deny: 'Missing exact native manager call proof' };
    nativeTools.set(native.call_id, { ...native, started: true });
    if (!await drainToolClosures($) || next.signal.aborted || completion) {
      nativeTools.delete(native.call_id);
      return { deny: 'Native manager call closure unavailable' };
    }
    const args = Object.fromEntries(Object.entries(event).filter(([key]) => !['tool', 'tool_use_id', 'agentId', 'consent'].includes(key)));
    const call = JSON.parse(JSON.stringify({ ...native, arguments: args }));
    if (!await attest($, '/manager-tool', { call })) return { deny: 'Native manager call proof unavailable' };
    try {
      if (!await current($) || next.signal.aborted || completion) return { deny: 'Native manager call proof expired' };
      return await next(event);
    }
    finally {
      pendingToolClosures.set(call.call_id, call);
      if (!next.signal.aborted) await drainToolClosures($);
    }
  }).catch((_, event, next) => {
    if (!next.called && managerMode() && event.tool.startsWith(toolPrefix)) {
      return { deny: 'Native manager call proof unavailable' };
    }
    return next(event);
  });
  on('turn.start', async ($, event, next) => {
    if (event.agentId !== undefined || revalidating) return next(event);
    waitingForTools = false;
    if (completion && (!await drainToolClosures($) || completion)) { await retire($); return next(event); }
    const observed = observation;
    activeTurn = event.turnId;
    const input = projection;
    projection = undefined;
    if (input && input.text !== event.text) { await retire($); return next(event); }
    const turn = { turn_id: activeTurn, state: 'running' };
    if (input) { turn.native_input_id = input.nonce; turn.native_message_id = input.messageID; admissions.delete(input.nonce); }
    if (await current($) && observed === observation) await observe($, '/turn', { turn, projection: input?.text });
    return next(event);
  });
  on('turn.complete', async ($, event, next) => {
    const observed = observation;
    const main = event.agentId === undefined && event.turnId === activeTurn;
    if (main) {
      activeTurn = '';
      if (managerMode()) {
        const done = { turn: { turn_id: event.turnId, state: 'completed', reason: event.reason } };
        completion = done;
        await drainToolClosures($);
        const result = await next(event);
        done.idle = true;
        if (done.sent) await drainToolClosures($);
        return result;
      }
      if (await current($) && observed === observation) await observe($, '/turn', { turn: { turn_id: event.turnId, state: 'completed', reason: event.reason } });
    }
    return next(event);
  });
  on('session.start', async ($, event, next) => {
    if (initialized) { await retire($); return next(event); }
    initialized = true;
    config = JSON.parse(await $.fs.read(__CONFIG_PATH__));
    const native = await $.session.version();
    worker = { native_session_id: await $.session.id(), generation: globalThis.crypto.randomUUID(), version: native.version };
    if (!await current($)) { await retire($); return next(event); }
    if (!(await report($)).ok) { await retire($); return next(event); }
    await observe($, '/turn', { turn: { turn_id: '', state: 'idle' } });
    if (revoked) return next(event);
    let reporting = false;
    timer = $.clock.every(250, async () => {
      if (reporting || revoked) return;
      reporting = true;
      try {
        if (!await current($)) { await retire($); return; }
        const observed = observation, recovering = revalidating;
        const reply = await report($, recovering === 'proof' ? 'revalidate' : '');
        if (!reply.ok) {
          if (!revoked && observed === observation) await retire($);
          return;
        }
        const result = JSON.parse(reply.text);
        // A live terminal and both plugins can precede the manager's MCP connection.
        if (waitingForTools) {
          const tools = await $.tool.list().catch(() => []);
          if (['publish', 'swarm_read_note'].every(name =>
            tools.some(tool => tool.mcp && tool.name === toolPrefix + name)) && await current($) && waitingForTools) {
            waitingForTools = false;
            await attest($, '/manager-idle', { turn_id: '' });
          }
        }
        if (managerMode() && !await drainToolClosures($)) return;
        if (recovering === 'proof') {
          if (result === true && !revoked && observed === observation) revalidating = 'confirm';
          return;
        }
        if (result === false && !revoked && observed === observation) {
          loseObservation();
          return;
        }
        if (recovering === 'confirm' && !revoked && observed === observation) {
          revalidating = '';
          finishRecovery(true);
        }
        const interrupt = result;
        if (!interrupt) return;
        let state = 'rejected';
        if (await current($) && observed === observation && activeTurn === interrupt.turn_id) {
          try { await $.turn.abort({ turnId: interrupt.turn_id }); state = 'accepted'; }
          catch { state = 'uncertain'; }
        }
        await runtime($, '/interrupt-result', { operation_id: interrupt.operation_id, turn_id: interrupt.turn_id, state });
      } finally { reporting = false; }
    });
    const result = await next(event);
    waitingForTools = managerMode() && activeTurn === '' && !revoked;
    return result;
  });
}
