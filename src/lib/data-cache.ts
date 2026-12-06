/**
 * 页面级数据缓存（「先出旧数据，再后台刷新」）。
 *
 * ## 解决什么问题
 *
 * 现在每个页面都是 `useEffect → 拉接口 → 骨架屏 → 出数据`。切走再切回来，又是骨架屏，
 * 哪怕数据一秒前刚拉过。用户对「切页要等一下」的感知，比首屏更强烈（切页是高频操作）。
 *
 * ## 用法（三步，不改变原有 loading/error 逻辑）
 *
 * ```ts
 * // 1) 先读缓存：命中就立刻出数据，骨架屏一闪都不闪
 * const cached = readCache<T>(`trae:${clientKey}`);
 * if (cached) { setData(cached); setLoading(false); }
 *
 * // 2) 缓存还新鲜就不联网（切来切去不打接口）
 * if (cached && isFresh(`trae:${clientKey}`)) return;
 *
 * // 3) 拉到新数据就写回
 * const fresh = await api.xxx();
 * setData(fresh);
 * writeCache(`trae:${clientKey}`, fresh);
 * ```
 *
 * ## 边界
 *
 * - **只缓存「读」接口**：任何写操作之后必须 `invalidate(key)`，否则用户会看到写之前的列表。
 * - 进程内 Map，不落盘：重启即空（首屏仍有后端自己的磁盘缓存兜底）。
 * - 上限 64 条，超了按写入时间淘汰最旧的（防止按 `clientKey` 之类切来切去把内存撑大）。
 */
interface Entry {
  at: number;
  data: unknown;
}

const DEFAULT_TTL_MS = 5 * 60_000;
const MAX_ENTRIES = 64;
const store = new Map<string, Entry>();

export function readCache<T>(key: string): T | null {
  const hit = store.get(key);
  return hit ? (hit.data as T) : null;
}

export function isFresh(key: string, ttlMs = DEFAULT_TTL_MS): boolean {
  const hit = store.get(key);
  return Boolean(hit) && Date.now() - hit!.at < ttlMs;
}

export function writeCache(key: string, data: unknown): void {
  store.set(key, { at: Date.now(), data });
  if (store.size > MAX_ENTRIES) {
    // Map 保持插入顺序：最早的 key 排在最前面。
    const oldest = store.keys().next();
    if (!oldest.done) store.delete(oldest.value);
  }
}

/** 写操作之后调用：让相关读缓存失效（下次进页面会重新拉）。 */
export function invalidate(prefix: string): void {
  for (const key of [...store.keys()]) {
    if (key.startsWith(prefix)) store.delete(key);
  }
}
