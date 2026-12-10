(invoke, output, emitMedia, save, read, now, catalog) => {
  "use strict";
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  const earlyExit = Object.freeze({});
  const tools = Object.create(null);
  const entries = Object.freeze(catalog.map(Object.freeze));
  for (const name of [...entries.map(item => item.name), "tool_search", "tool_describe"]) {
    tools[name] = async (args = {}) => {
      const result = parse(invoke(name, stringify(args)));
      if (!result.ok) throw new Error(result.error);
      try { return parse(result.value); }
      catch { return result.value; }
    };
  }
  const timers = new Map();
  let next = 0;
  let remaining = 200;
  const text = value => (typeof value === "string" ? value : stringify(value)) ?? "";
  const print = (value, shouldYield) => {
    const error = output(value, shouldYield);
    if (error) throw new Error(error);
  };
  const media = (kind, value) => {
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
    exit: () => { throw earlyExit; },
    store: (key, value) => {
      const encoded = stringify(value);
      if (encoded === undefined) throw new TypeError("store requires a JSON value");
      const error = save(String(key), encoded);
      if (error) throw new Error(error);
    },
    load: key => {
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
