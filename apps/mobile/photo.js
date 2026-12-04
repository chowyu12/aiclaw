import { t } from './locale.js'
// The kernel's image transport uses PNG and accepts at most 4 MiB per image.
export async function preparePhoto(file) {
  if (file.size > 32 * 1024 * 1024) throw Error(t('照片超过 32 MiB，请选择较小的照片'))
  const source = URL.createObjectURL(file)
  try {
    const image = new Image()
    image.src = source
    await image.decode()
    const scale = Math.min(1, 1024 / Math.max(image.naturalWidth, image.naturalHeight))
    const canvas = document.createElement('canvas')
    canvas.width = Math.max(1, Math.round(image.naturalWidth * scale))
    canvas.height = Math.max(1, Math.round(image.naturalHeight * scale))
    canvas.getContext('2d').drawImage(image, 0, 0, canvas.width, canvas.height)
    const result = canvas.toDataURL('image/png')
    if (!result.startsWith('data:image/png;base64,')) throw Error()
    const data = result.split(',')[1]
    if (data.length > 4 * Math.floor(4 * 1024 * 1024 / 3)) throw Error()
    return data
  } catch { throw Error(t('无法处理这张照片，请重新拍摄或选择其他照片')) }
  finally { URL.revokeObjectURL(source) }
}
