export const LOCAL_MODEL_PROVIDERS = [
  { id: "ollama", name: "Ollama", baseUrl: "http://127.0.0.1:11434/v1" },
  { id: "lm-studio", name: "LM Studio", baseUrl: "http://127.0.0.1:1234/v1" },
  { id: "local", name: "", baseUrl: "" },
] as const;
