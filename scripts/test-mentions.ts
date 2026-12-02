import { strict as assert } from "node:assert";
import { test } from "node:test";

import { activeReferences, applyMention, MAX_REFERENCES, mentionCandidates, mentionQuery, mentionTitle, skillQuery, skillCandidates, applySkill } from "../apps/desktop/src/renderer/mentions.ts";

test("slash skills only complete the leading token and preserve the remaining draft", () => {
  assert.deepEqual(skillQuery("/", 1), {start:0,query:""});
  assert.deepEqual(skillQuery("  /报告", 5), {start:2,query:"报告"});
  for (const text of ["正文 /report", "https://example.com", "/tmp/file", "/report done", "\n/report"]) assert.equal(skillQuery(text,text.length),null,text);
  assert.deepEqual(applySkill("/rep keep this",0,4,"report"),{text:"$report keep this",caret:8});
  assert.deepEqual(applySkill("  /",2,3,"report"),{text:"  $report ",caret:10});
});

test("skill search uses enabled names and descriptions, with name prefixes first", () => {
  const skills=[{name:"mail",description:"整理报告 / report helper",enabled:true},{name:"report",description:"Reports",enabled:true},{name:"disabled",description:"report",enabled:false}];
  assert.deepEqual(skillCandidates("REPORT",skills).map(s=>s.name),["report","mail"]);
  assert.deepEqual(skillCandidates("报告",skills).map(s=>s.name),["mail"]);
  assert.deepEqual(skillCandidates("",skills).map(s=>s.name),["mail","report"]);
});

/** 输入框里的 @ 引用会话：什么时候弹、插进去什么、发送时交哪几个。 */

test("@ 在开头或空白后面才算；@ 与光标之间有空白就不算", () => {
  assert.deepEqual(mentionQuery("@", 1), { start: 0, query: "" });
  assert.deepEqual(mentionQuery("看看 @周报", 6), { start: 3, query: "周报" });
  assert.equal(mentionQuery("mail@example.com", 16), null, "邮箱地址里的 @ 不弹");
  assert.equal(mentionQuery("@周报 然后", 6), null, "已经打完空格了");
  assert.deepEqual(mentionQuery("a @x b", 4), { start: 2, query: "x" }, "看的是光标前面");
});

test("选中后换成「@标题 」，光标落在后面；标题去掉换行、截断", () => {
  assert.deepEqual(applyMention("看看 @周 的", 3, 5, "周报"), { text: "看看 @周报  的", caret: 7 });
  assert.equal(mentionTitle("第一行\n第二行"), "第一行 第二行");
  assert.equal([...mentionTitle("长".repeat(300))].length, 160);
  assert.equal(mentionTitle(""), "未命名会话");
});

test("发送时只交还留在正文里的，按 id 去重、最多 16 个", () => {
  const bindings = [
    { id: "s1", title: "周报" },
    { id: "s2", title: "方案" },
    { id: "s1", title: "周报" },
  ];
  assert.deepEqual(activeReferences("照 @周报 写", bindings), [{ id: "s1", title: "周报" }]);
  const many = Array.from({ length: 20 }, (_, i) => ({ id: `s${i}`, title: `t${i}` }));
  const text = many.map((b) => `@${b.title}`).join(" ");
  assert.equal(activeReferences(text, many).length, MAX_REFERENCES);
});

test("session mentions rank displayed titles and keep recent matches within each rank", () => {
  const sessions = ["今天发布失败复盘", "发布复核", "发复小结", "发复", "发复", "其他"].map((title, i) => ({ id: String(i), title }));
  const candidates = (q: string) => mentionCandidates(q, [...sessions, sessions[0]!], "4").map(s => s.id);
  assert.deepEqual(candidates("发复"), ["3", "2", "0", "1"]);
  assert.deepEqual(candidates("复发"), []);
  assert.deepEqual(candidates(""), ["0", "1", "2", "3", "5"]);
  assert.deepEqual(mentionCandidates("UntIT", [{id:"1",title:""}], "", "Untitled"), [{id:"1",title:""}]);
  assert.deepEqual(mentionCandidates("发布", sessions, "", "新会话", 1).map(s => s.id), ["1"]);
});
