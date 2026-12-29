import { strict as assert } from "node:assert";
import { test } from "node:test";

import {
  formatModelMark,
  guessRoleByName,
  markConflict,
  modelHasRole,
  parseModelMark,
  channelOptions,
  roleCandidates,
} from "../apps/desktop/src/renderer/model-roles.ts";

/**
 * 模型能力标记。
 *
 * 与 Go 侧 protocol/roles_marks.go 是同一套规则，两边都有测试——解析不一致的
 * 表现是「界面上标了视觉，内核却仍走转述」，而那种错不会报出来。
 */

test("没有 # 的是旧记录：只做对话、窗口未知", () => {
  assert.deepEqual(parseModelMark("gpt-4.1"), { name: "gpt-4.1", roles: [], context: 0 });
  assert.deepEqual(parseModelMark("  gpt-4.1  "), { name: "gpt-4.1", roles: [], context: 0 });
});

test("解析能力标记，忽略大小写与空格", () => {
  assert.deepEqual(parseModelMark("qwen3-vl#vision"), {
    name: "qwen3-vl",
    roles: ["vision"],
    context: 0,
  });
  assert.deepEqual(parseModelMark("m# VISION , image "), {
    name: "m",
    roles: ["vision", "image"],
    context: 0,
  });
});

test("解析上下文窗口", () => {
  assert.deepEqual(parseModelMark("m@131072"), { name: "m", roles: [], context: 131072 });
  assert.deepEqual(parseModelMark("m#vision@200000"), {
    name: "m",
    roles: ["vision"],
    context: 200000,
  });
});

test("窗口不是正整数时当作没写——一个 0 以外的怪值会让内核提前压缩", () => {
  assert.equal(parseModelMark("m@abc").context, 0);
  assert.equal(parseModelMark("m@-5").context, 0);
  assert.equal(parseModelMark("m@").context, 0);
});

test("不认识的标记丢掉而不是报错——清单是手写的", () => {
  assert.deepEqual(parseModelMark("m#nonsense").roles, []);
  assert.deepEqual(parseModelMark("m#vision,nonsense").roles, ["vision"]);
  assert.deepEqual(parseModelMark("m#").roles, []);
});

test("写出来的顺序固定，否则配置文件会无谓地变动", () => {
  assert.equal(formatModelMark({ name: "m", roles: ["image", "vision"] }), "m#vision,image");
  assert.equal(formatModelMark({ name: "m", roles: [], context: 8192 }), "m@8192");
  assert.equal(
    formatModelMark({ name: "m", roles: ["vision"], context: 8192 }),
    "m#vision@8192",
  );
  assert.equal(formatModelMark({ name: "m", roles: [] }), "m");
  assert.equal(formatModelMark({ name: "  m  ", roles: ["tts"] }), "m#tts");
});

test("往返不丢信息", () => {
  const entry = formatModelMark({ name: "qwen-tts", roles: ["tts"], context: 32768 });
  assert.deepEqual(parseModelMark(entry), { name: "qwen-tts", roles: ["tts"], context: 32768 });
});

test("modelHasRole 只认标了的那个", () => {
  assert.equal(modelHasRole("m#vision", "vision"), true);
  assert.equal(modelHasRole("m#image", "vision"), false);
  assert.equal(modelHasRole("m", "vision"), false);
});

const providers = [
  { id: 1, name: "百炼", enabled: true, apiKeySet: true, models: ["qwen3-vl#vision", "wan#image", "chat"] },
  { id: 2, name: "没 Key", enabled: true, apiKeySet: false, models: ["x#vision"] },
  { id: 3, name: "停用", enabled: false, apiKeySet: true, models: ["y#vision"] },
];

test("候选只来自启用且配了 Key 的服务", () => {
  const vision = roleCandidates(providers, "vision");
  assert.deepEqual(vision.map((c) => `${c.providerName}/${c.model}`), ["百炼/qwen3-vl"]);
});

test("候选里的模型名不带标记——那是要发给服务的名字", () => {
  assert.equal(roleCandidates(providers, "image")[0]!.model, "wan");
});

test("候选带上窗口：选了之后那一格要能自动填", () => {
  const withWindow = [
    { id: 1, name: "百炼", enabled: true, apiKeySet: true, models: ["qwen3-vl#vision@131072"] },
  ];
  assert.equal(roleCandidates(withWindow, "vision")[0]!.context, 131072);
});

test("没有模型担任某角色时是空，不做兜底", () => {
  assert.deepEqual(roleCandidates(providers, "stt"), []);
});

test("按名字猜角色：只认最不会错的几个词", () => {
  assert.equal(guessRoleByName("qwen3-tts-flash"), "tts");
  assert.equal(guessRoleByName("MiniMax/speech-02-hd"), "tts");
  assert.equal(guessRoleByName("qwen3-asr-flash-2026-02-10"), "stt");
  assert.equal(guessRoleByName("wan2.7-image"), "image");
  assert.equal(guessRoleByName("qwen3-vl-plus"), "vision");
  assert.equal(guessRoleByName("qwen3.5-omni-plus"), null);
  assert.equal(guessRoleByName("deepseek-v4.1-flash"), null);
});

test("听写 / 朗读勾反了要当场提醒", () => {
  assert.match(markConflict("qwen3-tts-flash#stt"), /像朗读/);
  assert.match(markConflict("qwen3-asr-flash-2026-02-10#tts"), /像听写/);
  assert.equal(markConflict("qwen3-tts-flash#tts"), "");
  assert.equal(markConflict("qwen3-asr-flash#stt,tts"), "", "两个都勾的不算反");
  assert.equal(markConflict("qwen3.5-omni-plus#stt,tts"), "", "名字看不出来的不提醒");
});

test("刷新后根据渠道返回的能力筛选，排除明确不支持及未经验证的看图标记", () => {
  const provider = { ...providers[0]!, models: ["new", "blocked#vision", "old#vision"], modelRoutes: {
    new: { capabilities: { vision: "supported", contextWindow: 32768 } },
    blocked: { capabilities: { vision: "unsupported" } },
    old: { unverifiedRoles: ["vision"], evidence: { vision: { source: "model-mark" } }, capabilities: { vision: "supported" } },
  } };
  assert.deepEqual(roleCandidates([provider], "vision").map(c => [c.model, c.context]), [["new", 32768]]);
});

test("订阅模型可以在对话中看图，但不能充当独立多模态工具", () => {
  for (const type of ["chatgpt-plan", "github-copilot"]) {
    const channel = { ...providers[0]!, type, models: ["x#vision,image,stt,tts"],
      modelRoutes: { x: { capabilities: { vision: "supported" } } } };
    for (const role of ["vision", "image", "stt", "tts"] as const) {
      assert.deepEqual(roleCandidates([channel], role), []);
    }
  }
});

test("多模态渠道保留已启用项，订阅、缺凭据和缺能力分别说明原因", () => {
  const base = { enabled: true, apiKeySet: true, models: ["photo#vision"] };
  const providers = [
    { ...base, id: 1, name: "API" },
    { ...base, id: 2, name: "ChatGPT", type: "chatgpt-plan" },
    { ...base, id: 3, name: "未启用", enabled: false },
    { ...base, id: 4, name: "缺密钥", apiKeySet: false },
    { ...base, id: 5, name: "文本", models: ["text"] },
    { ...base, id: 6, name: "空", models: [] },
    { ...base, id: 7, name: "本地", apiKeySet: false, apiKeyOptional: true },
  ];
  const ids = roleCandidates(providers, "vision").map(c => c.providerId);
  assert.deepEqual(channelOptions(providers, "vision", ids).map(c => [c.provider.id, c.reason]), [
    [1, ""], [2, "订阅仅支持对话内看图"], [4, "未配置凭据"], [5, "无此能力的模型"], [6, "模型清单为空"], [7, ""],
  ]);
  assert.equal(channelOptions(providers, "image", [])[1]?.reason, "订阅不支持独立工具");
  const chat = channelOptions(providers, undefined, []);
  assert.equal(chat[1]?.reason, "");
  assert.equal(chat.find(c => c.provider.id === 6)?.reason, "");
});
