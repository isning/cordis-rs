use cordis_js_exact_prototype::HostExternal;
use std::sync::Arc;

/// T058 trusted-host `node:fs/promises` carrier.
pub fn dsh_node_fs_promises_adapter() -> HostExternal {
    HostExternal::Source(Arc::from(DSH_NODE_FS_PROMISES_SOURCE.as_bytes()))
}

/// T058 path adapter. It is lexical only and never grants filesystem authority.
pub fn dsh_node_path_t058_adapter() -> HostExternal {
    HostExternal::Source(Arc::from(DSH_NODE_PATH_T058_SOURCE.as_bytes()))
}

/// T058 Node crypto subset used by unchanged DSH atomic-write.
pub fn dsh_node_crypto_t058_adapter() -> HostExternal {
    HostExternal::Source(Arc::from(DSH_NODE_CRYPTO_T058_SOURCE.as_bytes()))
}

const DSH_NODE_PATH_T058_SOURCE: &str = r#"
const normalize=value=>{const absolute=String(value).startsWith('/'),out=[];for(const part of String(value).split('/')){if(!part||part==='.')continue;if(part==='..'){if(out.length&&out.at(-1)!=='..')out.pop();else if(!absolute)out.push('..')}else out.push(part)}return (absolute?'/':'')+out.join('/')|| (absolute?'/':'.')};
export const sep = '/';
export function isAbsolute(value) { return String(value).startsWith('/') }
export function join(...values) { return normalize(values.filter(Boolean).join('/')) }
export function dirname(value) { const normalized=normalize(value);if(normalized==='/')return '/';const at=normalized.lastIndexOf('/');return at<0?'.':at===0?'/':normalized.slice(0,at) }
export function basename(value,suffix='') { const name=String(value).split('/').filter(Boolean).at(-1)??'';return suffix&&name.endsWith(suffix)?name.slice(0,-suffix.length):name }
export function extname(value) { const name=basename(value); const at=name.lastIndexOf('.'); return at<=0?'':name.slice(at) }
export function resolve(...values) { let resolved='';for(let i=values.length-1;i>=-1;i--){const value=i>=0?String(values[i]):globalThis.__cordisOps.op_host_cwd();resolved=value+'/'+resolved;if(value.startsWith('/'))break}return normalize(resolved) }
export function relative(from,to) { const a=resolve(from).split('/').filter(Boolean),b=resolve(to).split('/').filter(Boolean); while(a.length&&b.length&&a[0]===b[0]){a.shift();b.shift()} return [...a.map(()=> '..'),...b].join('/') }
export const win32=Object.freeze({sep:'\\\\'});
export default {sep,isAbsolute,join,dirname,basename,extname,resolve,relative,win32};
"#;
const DSH_NODE_FS_PROMISES_SOURCE: &str = r#"
const ops=globalThis.__cordisOps;
function nodeError(code,errno,syscall,path,message){const error=new Error(`${code}: ${message}, ${syscall} '${path}'`);error.code=code;error.errno=errno;error.path=path;error.syscall=syscall;return error}
async function invoke(syscall,path,promise){try{return await promise}catch(error){const text=String(error?.message??error);const at=text.indexOf('FSERR:');if(at>=0){const [_,errno,code,...message]=text.slice(at).split(':');throw nodeError(code,-Number(errno),syscall,path,message.join(':'))}throw nodeError('EIO',-5,syscall,path,text)}}
const bytes=data=>typeof data==='string'?Array.from(new TextEncoder().encode(data)):Array.from(new Uint8Array(data.buffer??data,data.byteOffset??0,data.byteLength??data.length));
export async function readFile(path,encoding){const value=Uint8Array.from(await invoke('open',String(path),ops.op_filesystem_read(String(path))));const enc=typeof encoding==='string'?encoding:encoding?.encoding;return enc===undefined?value:new TextDecoder(enc).decode(value)}
export async function writeFile(path,data,options={}){const value=typeof options==='string'?{flag:options}:options;await invoke('open',String(path),ops.op_filesystem_write(String(path),bytes(data),value.flag??'w',value.mode??438))}
export async function mkdir(path,options={}){await invoke('mkdir',String(path),ops.op_filesystem_mkdir(String(path),options.recursive===true,options.mode??511))}
export async function rename(from,to){await invoke('rename',String(from),ops.op_filesystem_rename(String(from),String(to)))}
export async function rm(path,options={}){await invoke('unlink',String(path),ops.op_filesystem_remove(String(path),options.force===true))}
export async function lstat(path){const value=await invoke('lstat',String(path),ops.op_filesystem_lstat(String(path)));return Object.freeze({...value,isFile:()=>value.file,isDirectory:()=>value.directory,isSymbolicLink:()=>value.symlink})}
export const constants=Object.freeze({F_OK:0});
export async function access(path){await lstat(path)}
export async function realpath(path){return invoke('realpath',String(path),ops.op_filesystem_realpath(String(path)))}
export default {readFile,writeFile,mkdir,rename,rm,lstat,access,realpath,constants};
"#;
const DSH_NODE_CRYPTO_T058_SOURCE: &str = r#"
export function randomBytes(n){const v=crypto.getRandomValues(new Uint8Array(n));return {toString(encoding){if(encoding!=='hex')throw new TypeError('only hex encoding is supported');return [...v].map(x=>x.toString(16).padStart(2,'0')).join('')}}}
export function createHash(algorithm){if(algorithm!=='sha256')throw new TypeError('only sha256 is supported');let value='';return {update(chunk){value+=String(chunk);return this},digest(encoding){if(encoding!=='hex')throw new TypeError('only hex encoding is supported');return globalThis.__cordisOps.op_host_sha256(value)}}}
"#;
