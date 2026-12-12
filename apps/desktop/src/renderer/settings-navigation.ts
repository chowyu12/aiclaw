import { computed } from "vue";
import type { store } from "./store";
import { t } from "./i18n";

type SettingsLink = { id: Exclude<typeof store.view, "chat">; label: string; note: string };
export const navigationGroups = computed<{ label: string; items: SettingsLink[] }[]>(() => [
  { label: t("偏好设置"), items: [
    { id: "settings", label: t("配置"), note: t("默认模型、审批档位、数据") },
    { id: "theme", label: t("主题"), note: t("配色、字体、字号") },
  ] },
  { label: t("服务与扩展"), items: [
    { id: "providers", label: t("模型服务"), note: t("端点、Key、模型清单") },
    { id: "search", label: t("搜索引擎"), note: t("Tavily、SerpAPI、阿里云 IQS，启用后模型能联网搜") },
    { id: "plugins", label: t("插件"), note: t("邮件、computer use，以及从目录装的插件") },
    { id: "connections", label: t("连接"), note: t("管理消息渠道和会话授权") },
    { id: "mcp", label: "MCP", note: t("第三方 MCP server，stdio 或 HTTP") },
    { id: "skills", label: t("技能"), note: t("本地 SKILL.md，也认 Claude Code / Codex 的") },
  ] },
  { label: t("会话与任务"), items: [
    { id: "memory", label: t("记忆"), note: t("查看全局偏好和工作区记忆") },
    { id: "schedules", label: t("定时任务"), note: t("定时执行或在原会话持续跟进") },
    { id: "archived", label: t("已归档"), note: t("收起来的会话，可以恢复或彻底删除") },
    { id: "usage", label: t("用量"), note: t("token、模型调用、工具与技能") },
  ] },
  { label: "", items: [
    { id: "about", label: t("关于"), note: t("版本信息与更新日志") },
  ] },
]);
