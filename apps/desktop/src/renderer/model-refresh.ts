import { reactive } from "vue";
import { actions, store } from "./store";
import { mergeModelCatalog } from "./model-choices";
import { t } from "./i18n";

export const refreshing = reactive(new Set<number>());

export async function refreshCatalog(id: number) {
  const current = () => store.providers.find(item => item.id === id);
  const provider = current();
  if (!provider || refreshing.has(id)) throw new Error(t("请稍后重试"));
  refreshing.add(id);
  try {
    if (provider.type === "github-copilot") {
      const connect = window.aiclaw.providers.connectCopilot;
      if (!connect) throw new Error(t("此渠道需手动维护模型清单"));
      await connect({ phase: "refresh", providerId: id });
      await actions.loadProviders();
      if (store.providersError) throw new Error(store.providersError);
      const models = current()?.models ?? [];
      return { count: models.length, first: models[0] };
    }
    const remote = await actions.fetchProviderModels(id);
    const latest = current();
    if (!latest || !latest.enabled || latest.baseUrl !== provider.baseUrl || latest.type !== provider.type) {
      throw new Error(t("渠道已变化，请重试"));
    }
    if (latest.type === "chatgpt-plan") {
      // The kernel merges subscriptions atomically with the capability cache.
      await actions.loadProviders();
      if (store.providersError) throw new Error(store.providersError);
      return { count: remote.length, first: current()?.models[0] };
    }
    const models = mergeModelCatalog(latest.models, remote);
    if (models.length !== latest.models.length) {
      await actions.updateProvider({ id, models });
    } else {
      // 即使模型名未变，端点返回的能力缓存也可能已更新。
      await actions.loadProviders();
      if (store.providersError) throw new Error(store.providersError);
    }
    return { count: remote.length, first: models[0] };
  } finally {
    refreshing.delete(id);
  }
}
