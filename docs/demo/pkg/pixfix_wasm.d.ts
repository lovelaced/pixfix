/* tslint:disable */
/* eslint-disable */

/**
 * Normalize an image (PNG/JPEG bytes) with the default snap pipeline.
 *
 * - `colors`: quantization palette size; 0 skips quantization, otherwise
 *   clamped to at least 2.
 * - `coarsen`: integer pitch multiplier (1 = off), same as `--coarsen`.
 *
 * Returns `{ png: Uint8Array, pitchX, pitchY, confidence, logicalW,
 * logicalH, accepted, guessPitch }` where the grid fields are null when
 * detection declined to snap (`accepted: false`; `guessPitch` then carries
 * the best guess, if any).
 */
export function normalize(png_bytes: Uint8Array, colors: number, coarsen: number): any;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly normalize: (a: number, b: number, c: number, d: number, e: number) => void;
    readonly __wbindgen_export: (a: number) => void;
    readonly __wbindgen_add_to_stack_pointer: (a: number) => number;
    readonly __wbindgen_export2: (a: number, b: number) => number;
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
