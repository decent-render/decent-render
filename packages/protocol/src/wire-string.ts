import {z} from 'zod';

// Rust's js_len counts UTF-16 code units. Zod's .max() can count Unicode
// code points instead, so use the protocol's unit explicitly on both channels.
export const wireString = (maxUnits: number) =>
	z.string().refine((value) => value.length <= maxUnits, {
		message: `at most ${maxUnits} UTF-16 code units`,
	});

export const taskError = wireString(500);
