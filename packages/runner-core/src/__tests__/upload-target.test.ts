import {describe, expect, it} from 'vitest';
import {assertPublicUploadTarget, isPublicAddress} from '../upload-target.js';

const strict = {} as Record<string, string | undefined>;
const resolveTo = (...addresses: string[]) => async () => addresses.map((address) => ({address}));

describe('upload target rule', () => {
	it('allows a public https host', async () => {
		await expect(assertPublicUploadTarget('https://bucket.example.com/a.mp4?sig=1', resolveTo('104.18.1.1'), strict)).resolves.toBeUndefined();
	});
	it('refuses http, private literals, private DNS answers and unresolvable hosts', async () => {
		await expect(assertPublicUploadTarget('http://bucket.example.com/a', resolveTo('104.18.1.1'), strict)).rejects.toThrow('https');
		await expect(assertPublicUploadTarget('https://192.168.1.10/a', resolveTo(), strict)).rejects.toThrow('private network');
		await expect(assertPublicUploadTarget('https://[::1]/a', resolveTo(), strict)).rejects.toThrow('private network');
		await expect(assertPublicUploadTarget('https://nas.example.com/a', resolveTo('104.18.1.1', '10.0.0.5'), strict)).rejects.toThrow('private network');
		await expect(assertPublicUploadTarget('https://nowhere.example.com/a', resolveTo(), strict)).rejects.toThrow('did not resolve');
	});
	it('never puts the link in the error', async () => {
		await expect(assertPublicUploadTarget('https://10.0.0.1/secret?X-Amz-Signature=abc', resolveTo(), strict)).rejects.not.toThrow('X-Amz-Signature');
	});
	it('local development switch lifts the rule', async () => {
		await expect(assertPublicUploadTarget('http://127.0.0.1:9000/out', resolveTo(), {DECENT_RENDER_ALLOW_LOCAL_UPLOAD: '1'})).resolves.toBeUndefined();
	});
	it('classifies addresses', () => {
		expect(['8.8.8.8', '2606:4700::1'].map(isPublicAddress)).toEqual([true, true]);
		expect(['127.0.0.1', '169.254.169.254', '172.16.3.4', 'fd00::1', 'fe80::1', '::ffff:10.0.0.1'].map(isPublicAddress)).toEqual([false, false, false, false, false, false]);
	});
});
