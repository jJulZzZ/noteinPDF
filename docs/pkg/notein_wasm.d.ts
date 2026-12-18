/* tslint:disable */
/* eslint-disable */
export function inspect_zip_bytes(zip_bytes: Uint8Array, mime_type: string): string;
export function unpack_dbfile_archive(dbfile_bytes: Uint8Array, fallback_name: string): UnpackedDbfile;
export function build_pdf_from_sql_data(pages_json: string, packed_blobs: Uint8Array, embedded_pdf: Uint8Array | null | undefined, title: string, raw_only: boolean, render_background: boolean, image_assets?: Uint8Array | null): Uint8Array;
export function build_pdf_page_subset_from_sql_data(pages_json: string, packed_blobs: Uint8Array, embedded_pdf: Uint8Array | null | undefined, title: string, page_indices: Uint32Array, render_background: boolean, image_assets?: Uint8Array | null): Uint8Array;
export class UnpackedDbfile {
  private constructor();
  free(): void;
  take_sqlite_bytes(): Uint8Array | undefined;
  take_embedded_pdf_bytes(): Uint8Array | undefined;
  take_image_assets_bytes(): Uint8Array | undefined;
  readonly has_images: boolean;
  readonly has_sqlite: boolean;
  readonly warnings_json: string;
  readonly has_embedded_pdf: boolean;
  readonly title: string;
  readonly note_id: string;
}

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
  readonly memory: WebAssembly.Memory;
  readonly __wbg_unpackeddbfile_free: (a: number, b: number) => void;
  readonly build_pdf_from_sql_data: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: number, j: number, k: number, l: number, m: number) => void;
  readonly build_pdf_page_subset_from_sql_data: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: number, j: number, k: number, l: number, m: number, n: number) => void;
  readonly inspect_zip_bytes: (a: number, b: number, c: number, d: number, e: number) => void;
  readonly unpack_dbfile_archive: (a: number, b: number, c: number, d: number, e: number) => void;
  readonly unpackeddbfile_has_embedded_pdf: (a: number) => number;
  readonly unpackeddbfile_has_images: (a: number) => number;
  readonly unpackeddbfile_has_sqlite: (a: number) => number;
  readonly unpackeddbfile_note_id: (a: number, b: number) => void;
  readonly unpackeddbfile_take_embedded_pdf_bytes: (a: number, b: number) => void;
  readonly unpackeddbfile_take_image_assets_bytes: (a: number, b: number) => void;
  readonly unpackeddbfile_take_sqlite_bytes: (a: number, b: number) => void;
  readonly unpackeddbfile_title: (a: number, b: number) => void;
  readonly unpackeddbfile_warnings_json: (a: number, b: number) => void;
  readonly __wbindgen_export_0: (a: number) => void;
  readonly __wbindgen_add_to_stack_pointer: (a: number) => number;
  readonly __wbindgen_export_1: (a: number, b: number) => number;
  readonly __wbindgen_export_2: (a: number, b: number, c: number, d: number) => number;
  readonly __wbindgen_export_3: (a: number, b: number, c: number) => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;
/**
* Instantiates the given `module`, which can either be bytes or
* a precompiled `WebAssembly.Module`.
*
* @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
*
* @returns {InitOutput}
*/
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
* If `module_or_path` is {RequestInfo} or {URL}, makes a request and
* for everything else, calls `WebAssembly.instantiate` directly.
*
* @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
*
* @returns {Promise<InitOutput>}
*/
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
