/**
 * 「这个扩展名能不能出图」——**唯一判据**（0.7.0，owner 2026-12-11）。
 *
 * 为什么前端也要有一份：灵感板的「加到灵感板」入口在贴图窗里，菜单要**按当前文件**
 * 决定这一条出不出现；问后端要多一次 IPC 且菜单会先弹出来再跳一下。
 * 所以这里照抄 `core/src/formats.rs` 的两张表 —— **改那边必须同时改这里**
 * （后端 `am_board_add_paths` 也独立判一次，前端这份只负责"菜单长什么样"，
 * 判错了最多是多一条点了会被拒的菜单项，不会真的把文件放上板）。
 *
 * 三张表的语义（别混）：
 * - `IMAGE_EXTS`：认得出是图（入库时分类用），**不等于**能出图（.xcf / .cdr 认得但出不了）；
 * - `BUILTIN`：内置管线能出图（解码原图 / 抠内嵌预览）；
 * - `SHELL`：系统缩略图提供者能出图（装了 HEIF 扩展、Adobe 的 PDF/AI 提供者、Media Foundation…）。
 * 后两张表任一命中 = 能出图 = 能上灵感板。
 */

import { PREVIEWABLE_KINDS } from "../types";
import { isPluginThumbExt } from "./pluginBindings";

/** 内置管线（`formats.rs::builtin_thumbable`） */
const BUILTIN = new Set([
  "png", "apng", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp", "ico", "cur",
  "tif", "tiff", "tga", "dds", "hdr", "exr", "pnm", "pbm", "pgm", "ppm",
  "qoi", "ff", "avif", "avifs",
  /* 内嵌预览路线 */
  "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "dng", "raf",
  "orf", "rw2", "rwl", "srw", "pef", "raw", "3fr", "fff", "iiq", "mos",
  "mrw", "mef", "erf", "kdc", "dcr", "x3f", "psd", "psb",
]);

/** 系统缩略图提供者（`formats.rs::shell_thumbable`） */
const SHELL = new Set([
  "heic", "heif", "avif", "avifs", "jxl", "jp2", "j2k", "svg", "eps",
  "wmf", "emf",
  "psd", "psb", "ai", "indd", "sketch", "fig", "xd", "afdesign", "afphoto",
  "pdf",
  "mp4", "m4v", "mov", "avi", "mkv", "webm", "wmv", "flv", "mpg", "mpeg", "ts",
  "mp3", "wav", "flac", "aac", "m4a", "ogg",
  "blend", "obj", "fbx", "3ds", "stl", "gltf", "glb", "max",
]);

export function extOf(name: string): string {
  const i = name.lastIndexOf(".");
  return i > 0 ? name.slice(i + 1).toLowerCase() : "";
}

/** 能不能出图（= 能不能上灵感板、主界面能不能显示成图） */
export function canThumb(extOrName: string): boolean {
  const e = extOrName.includes(".") ? extOf(extOrName) : extOrName.toLowerCase();
  return BUILTIN.has(e) || SHELL.has(e) || isPluginThumbExt(e);
}

/** 素材是否**可预览**：内置类型（图片/视频）或插件缩略图绑定（AM-0055） */
export function isPreviewable(a: { kind: number; ext?: string }): boolean {
  return PREVIEWABLE_KINDS.has(a.kind) || !!a.ext && canThumb(a.ext);
}
