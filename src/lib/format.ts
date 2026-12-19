const MB = 1024 * 1024

/** A transfer rate somebody can read at a glance. */
export function humanRate(bytesPerSecond: number) {
  if (bytesPerSecond >= MB) return `${(bytesPerSecond / MB).toFixed(1)} MB/s`
  if (bytesPerSecond >= 1024) return `${Math.round(bytesPerSecond / 1024)} KB/s`
  return `${Math.round(bytesPerSecond)} B/s`
}

/**
 * What a ledger row is called where a person reads it: the file's name, or for
 * a Steam recording, which is a session folder inside its clip, the clip's.
 * The core says the same in notifications (`steam::display_name`).
 */
export function displayName(path: string) {
  const parts = path.split(/[\\/]/)
  const [clip, video] = [parts[parts.length - 3], parts[parts.length - 2]]
  if (clip && /^clip_\d+_\d{8}_\d{6}/.test(clip) && video?.toLowerCase() === 'video') return clip
  return parts.pop() ?? path
}
