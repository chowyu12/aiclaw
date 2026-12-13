import { t } from './locale.js'
import { parseModelMark, guessRoleByName } from '../desktop/src/renderer/model-roles.ts'

const roleLabels = { vision: '图片理解', image: '图片生成', tts: '语音合成', stt: '语音转写' }

export function describeModel(entry, routes) {
  const { name, roles, context } = parseModelMark(entry)
  const route = routes?.[name]
  const caps = route?.capabilities || {}
  const marks = roles.filter(role => !route?.unverifiedRoles?.includes(role))
  const vision = route?.unverifiedRoles?.includes('vision') && route.evidence?.vision?.source === 'model-mark'
    ? undefined : caps.vision
  const labels = new Set(marks.filter(role => role !== 'vision' || vision !== 'unsupported').map(role => t(roleLabels[role])))
  if (vision === 'supported') labels.add(t(roleLabels.vision))
  const hint = guessRoleByName(name)
  if (!marks.length && hint && !labels.has(t(roleLabels[hint])) && !(hint === 'vision' && vision === 'unsupported'))
    labels.add(t('{role}（推测）', {role:t(roleLabels[hint])}))
  if (caps.tools === 'supported') labels.add(t('工具调用'))
  if (caps.reasoning === 'supported') labels.add(t('推理'))
  if (caps.audioInput === 'supported') labels.add(t('音频输入'))
  if (!labels.size) labels.add(t('能力未标注'))
  const window = caps.contextWindow || context
  if (window) labels.add(t('{count} 上下文', {count:window.toLocaleString('en-US')}))
  const seesImages = vision === 'supported' || (vision !== 'unsupported' && marks.includes('vision'))
  const supportedRoles = [...marks.filter(role => role !== 'vision'), ...(seesImages ? ['vision'] : [])]
  return { name, label: [...labels].join(' · '), vision, supportedRoles, inferredVision: hint === 'vision' && !vision && !marks.includes('vision'),
    seesImages }
}
