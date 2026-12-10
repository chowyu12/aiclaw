(host, catalog, parallelLimit) => {
  "use strict";
  const { invoke, startBatch, nextBatch, output, emitMedia, save, read, now } = host;
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  const resolved = Promise.resolve();
  const schedule = resolved.then.bind(resolved);
  const earlyExit = Object.freeze({});
  const tools = Object.create(null);
  const entries = Object.freeze(catalog.map(Object.freeze));
  let reads = [];

  const decode = raw => {
    const result = parse(raw);
    if (!result.ok) throw new Error(result.error);
    try { return parse(result.value); }
    catch { return result.value; }
  };
  const settle = (call, raw) => {
    try { call.resolve(decode(raw)); }
    catch (error) { call.reject(error); }
  };
  const flush = () => {
    if (!reads.length) return;
    const batch = reads;
    reads = [];
    if (batch.length === 1) {
      const [call] = batch;
      settle(call, invoke(call.name, call.arguments));
      return;
    }
    const error = startBatch(stringify(batch.map(({ name, arguments: args }) => ({ name, arguments: args }))));
    if (error) {
      for (const call of batch) call.reject(new Error(error));
      return;
    }
    for (const call of batch) settle(call, nextBatch());
  };

  for (const { name, parallelRead } of [...entries, {name:"tool_search",parallelRead:true}, {name:"tool_describe",parallelRead:true}]) {
    tools[name] = async (args = {}) => {
      const input = stringify(args);
      if (input === undefined) throw new TypeError("Expected JSON tool arguments");
      if (!parallelRead) {
        flush();
        return decode(invoke(name, input));
      }
      return new Promise((resolve, reject) => {
        if (reads.length >= parallelLimit) flush();
        if (!reads.length) schedule(flush);
        reads.push({ name, arguments: input, resolve, reject });
      });
    };
  }
  const timers = new Map();
  let next = 0;
  let remaining = 200;
  const text = value => (typeof value === "string" ? value : stringify(value)) ?? "";
  const print = (value, shouldYield) => {
    flush();
    const error = output(value, shouldYield);
    if (error) throw new Error(error);
  };
  const media = (kind, value) => {
    flush();
    const encoded = stringify(value);
    if (encoded === undefined) throw new TypeError("Expected media content");
    const error = emitMedia(kind, encoded);
    if (error) throw new Error(error);
  };
  const globals = {
    // A blocking Atomics.wait call would bypass the VM interrupt handler.
    Atomics: undefined,
    SharedArrayBuffer: undefined,
    tools: Object.freeze(tools),
    ALL_TOOLS: entries,
    text: value => print(text(value) + "\n", false),
    image: value => media("image", value),
    generatedImage: value => media("generatedImage", value),
    audio: value => media("audio", value),
    notify: value => print(text(value) + "\n", true),
    yield_control: () => print("", true),
    exit: () => { flush(); throw earlyExit; },
    store: (key, value) => {
      flush();
      const encoded = stringify(value);
      if (encoded === undefined) throw new TypeError("store requires a JSON value");
      const error = save(String(key), encoded);
      if (error) throw new Error(error);
    },
    load: key => {
      flush();
      const result = parse(read(String(key)));
      if (result.Err !== undefined) throw new Error(result.Err);
      return result.Ok ? parse(result.Ok) : undefined;
    },
    setTimeout: (fn, delay = 0, ...args) => {
      if (typeof fn !== "function") throw new TypeError("Timer callback must be a function");
      if (remaining <= 0) throw new Error("Code Mode timer limit exceeded");
      remaining--;
      const id = ++next;
      const milliseconds = Math.max(0, Math.min(60_000, Number(delay) || 0));
      timers.set(id, { when: now() + milliseconds, fn, args });
      return id;
    },
    clearTimeout: id => { timers.delete(id); },
  };
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { value });
  }
  return {
    earlyExit,
    flush,
    timer: () => {
      let earliest;
      for (const candidate of timers.entries()) {
        if (!earliest || candidate[1].when < earliest[1].when) earliest = candidate;
      }
      if (!earliest) return -1;
      const [id, timer] = earliest;
      const delay = timer.when - now();
      if (delay > 0) return delay;
      timers.delete(id);
      timer.fn(...timer.args);
      return 0;
    },
  };
}
