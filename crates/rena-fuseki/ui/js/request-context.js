/* CH: fixed dataset ownership, bounded reads and explicit uncertain writes. */
"use strict";
let selected = null;
let epoch = 0;
const requests = new Set();

export class ContextChanged extends Error {
  constructor() { super("数据集上下文已变化，旧响应已丢弃"); this.name="ContextChanged"; }
}
export function captureContext() { return Object.freeze({dataset:selected,epoch}); }
export function contextCurrent(scope) { return !scope || scope.dataset===selected && scope.epoch===epoch; }
export function isContextChanged(error) { return error?.name==="ContextChanged"; }
export function changeContext(dataset, force=false) {
  if (!force && dataset===selected) return captureContext();
  selected = dataset || null;
  epoch += 1;
  for (const record of requests) if (!record.mutation && record.scope) record.controller.abort(new ContextChanged());
  return captureContext();
}
export function selectedDataset() { return selected; }
export async function readBoundedText(response, maxBytes=8*1024*1024) {
  const advertised=response.headers.get("content-length");
  if (advertised!==null && (!/^\d+$/.test(advertised) || Number(advertised)>maxBytes)) {
    await response.body?.cancel();
    throw new Error("服务响应超过允许大小");
  }
  if (!response.body) return "";
  const reader=response.body.getReader();
  const chunks=[]; let size=0;
  try {
    while (true) {
      const {done,value}=await reader.read();
      if (done) break;
      size+=value.byteLength;
      if (size>maxBytes) throw new Error("服务响应超过允许大小");
      chunks.push(value);
    }
  } catch(error) {
    await reader.cancel().catch(()=>{});
    throw error;
  } finally { reader.releaseLock(); }
  const bytes=new Uint8Array(size);
  let at=0;
  for (const chunk of chunks) { bytes.set(chunk,at); at+=chunk.byteLength; }
  return new TextDecoder("utf-8",{fatal:true}).decode(bytes);
}
export async function scopedText(url, options={}, policy={}) {
  const {scope=captureContext(),mutation=false,timeoutMs=15000,maxBytes=8*1024*1024,fetcher=globalThis.fetch}=policy;
  if (!contextCurrent(scope)) throw new ContextChanged();
  if (requests.size>=32) throw new Error("界面请求过多，请等待当前操作结束");
  const controller=new AbortController();
  const record={controller,scope,mutation};
  const forward=()=>controller.abort(options.signal.reason);
  if (options.signal?.aborted) forward();
  else options.signal?.addEventListener("abort",forward,{once:true});
  const timer=setTimeout(()=>controller.abort(new Error("请求超时")),timeoutMs);
  requests.add(record);
  try {
    const response=await fetcher(url,{...options,signal:controller.signal,credentials:"same-origin",redirect:"error",cache:"no-store"});
    const body=await readBoundedText(response,maxBytes);
    if (!contextCurrent(scope)) throw new ContextChanged();
    return {status:response.status,body,headers:response.headers,scope,outcomeUnknown:mutation&&response.status>=500};
  } catch(error) {
    if (!contextCurrent(scope) || isContextChanged(error)) throw new ContextChanged();
    if (mutation) {
      const uncertain=new Error("未收到可确认的写入结果。请查证原目标或请求标识，不要重复创建新请求。");
      uncertain.name="OutcomeUnknown";
      uncertain.cause=error;
      throw uncertain;
    }
    throw error;
  } finally {
    clearTimeout(timer);
    requests.delete(record);
    options.signal?.removeEventListener("abort",forward);
  }
}
