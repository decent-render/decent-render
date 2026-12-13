/**
 * Bounds shared with Rust (protocol.rs), so both sides refuse the same
 * frames: no value travels that the other side cannot hold.
 */
export const MAX_SLOTS = 16;
export const MAX_BUSY = 1000;
export const MAX_TASK_ITEMS = 200;
export const MAX_URL_LENGTH = 4096;
export const MAX_ID_LENGTH = 128;
/**
 * Item ids and output names: lowercase, starting with a letter or digit, so
 * neither can be `.` or `..` nor collide on a case-insensitive disk.
 */
export const ITEM_ID = /^[a-z0-9][a-z0-9._-]{0,63}$/;
export const OUTPUT_NAME = /^[a-z0-9][a-z0-9._-]{0,63}$/;
