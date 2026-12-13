export const enterprise = [
  { id: 'azure', label: 'Azure OpenAI', protocol: 'responses', location: 'resource' },
  { id: 'azure-foundry-claude', label: 'Azure Foundry Claude', protocol: 'anthropic-messages', location: 'resource', manualOnly: true },
  { id: 'bedrock', label: 'Amazon Bedrock', protocol: 'anthropic-messages', location: 'region', manualOnly: true },
  { id: 'bedrock-openai', label: 'Bedrock (OpenAI API)', protocol: 'chat-completions', location: 'region', manualOnly: true },
]

export function manualCatalog(type) {
  return enterprise.some(preset => preset.id === type && preset.manualOnly)
}
