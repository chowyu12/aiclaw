export const OPENAI_DEFAULT_MODEL = "gpt-6.3-astra";

export const API_MODEL_PROVIDERS = [
  { id: "openai", label: "OpenAI", baseUrl: "https://api.openai.com/v1", protocol: "responses" },
  { id: "claude", label: "Anthropic", baseUrl: "https://api.anthropic.com/v1", protocol: "anthropic-messages" },
  { id: "openrouter", label: "OpenRouter", baseUrl: "https://openrouter.ai/api/v1" },
  { id: "gemini", label: "Google Gemini", baseUrl: "https://generativelanguage.googleapis.com/v1beta", protocol: "gemini" },
  { id: "deepseek", label: "DeepSeek", baseUrl: "https://api.deepseek.com/v1" },
  { id: "kimi-global", label: "Moonshot Kimi", baseUrl: "https://api.moonshot.ai/v1" },
  { id: "kimi", label: "Moonshot Kimi (CN)", baseUrl: "https://api.moonshot.cn/v1" },
  { id: "qwen-global", label: "Alibaba Qwen", baseUrl: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1" },
  { id: "qwen", label: "阿里云百炼", baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1" },
  { id: "qwen-token-plan", label: "百炼 Token Plan", baseUrl: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1" },
  { id: "zai", label: "Z.ai GLM", baseUrl: "https://api.z.ai/api/paas/v4" },
  { id: "zhipu", label: "Zhipu GLM (CN)", baseUrl: "https://open.bigmodel.cn/api/paas/v4" },
  { id: "minimax", label: "MiniMax", baseUrl: "https://api.minimax.io/v1" },
  { id: "minimax-cn", label: "MiniMax (CN)", baseUrl: "https://api.minimax.cn/v1" },
  { id: "xai", label: "xAI", baseUrl: "https://api.x.ai/v1" },
  { id: "groq", label: "Groq", baseUrl: "https://api.groq.com/openai/v1" },
  { id: "mistral", label: "Mistral", baseUrl: "https://api.mistral.ai/v1" },
] as const;
