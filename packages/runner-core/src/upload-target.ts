/**
 * Where a node may upload a finished render.
 *
 * With "the caller names where the file lands" (farm no-storage step 1) the
 * upload link can come from a tenant, not only from the farm's own storage.
 * The node is someone's Mac on a home or office network, so a link must not
 * be able to aim it at that network: the host must be https and resolve only
 * to public addresses, and the PUT never follows redirects (a public host
 * could otherwise bounce it to a private one). Resolve-then-connect leaves a
 * DNS-rebinding gap; with redirects off and public-only answers it is the
 * same bar the farm's own webhook sender meets minus address pinning.
 *
 * DECENT_RENDER_ALLOW_LOCAL_UPLOAD=1 lifts the rule for tests and local
 * development (uploads to 127.0.0.1 / .test hosts).
 */

import {lookup} from 'node:dns/promises';
import {BlockList, isIP} from 'node:net';

const blocked4 = new BlockList();
for (const [net, prefix] of [
	['0.0.0.0', 8], ['10.0.0.0', 8], ['100.64.0.0', 10], ['127.0.0.0', 8], ['169.254.0.0', 16],
	['172.16.0.0', 12], ['192.0.0.0', 24], ['192.0.2.0', 24], ['192.88.99.0', 24], ['192.168.0.0', 16],
	['198.18.0.0', 15], ['198.51.100.0', 24], ['203.0.113.0', 24], ['224.0.0.0', 4], ['240.0.0.0', 4],
] as const) blocked4.addSubnet(net, prefix, 'ipv4');

const public6 = new BlockList();
public6.addSubnet('2000::', 3, 'ipv6');
const blocked6 = new BlockList();
for (const [net, prefix] of [
	['2001::', 23], ['2001:db8::', 32], ['2002::', 16], ['3fff::', 20],
] as const) blocked6.addSubnet(net, prefix, 'ipv6');

export function isPublicAddress(address: string): boolean {
	const a = address.startsWith('[') ? address.slice(1, -1) : address;
	const family = isIP(a);
	if (family === 4) return !blocked4.check(a, 'ipv4');
	if (family === 6) return public6.check(a, 'ipv6') && !blocked6.check(a, 'ipv6');
	return false;
}

type Resolver = (host: string) => Promise<Array<{address: string}>>;
const defaultResolver: Resolver = (host) => lookup(host, {all: true, verbatim: true});

/** Throws (with a message that never contains the link) when the target is not allowed. */
export async function assertPublicUploadTarget(
	link: string,
	resolve: Resolver = defaultResolver,
	env: Record<string, string | undefined> = process.env,
): Promise<void> {
	if (env.DECENT_RENDER_ALLOW_LOCAL_UPLOAD === '1') return;
	let url: URL;
	try {
		url = new URL(link);
	} catch {
		throw new Error('output upload refused: the upload link is not a valid URL');
	}
	if (url.protocol !== 'https:') throw new Error('output upload refused: the upload link must use https');
	const host = url.hostname.startsWith('[') ? url.hostname.slice(1, -1) : url.hostname;
	const addresses = isIP(host) ? [{address: host}] : await resolve(host).catch(() => []);
	if (addresses.length === 0) throw new Error('output upload refused: the upload host did not resolve');
	if (addresses.some(({address}) => !isPublicAddress(address))) {
		throw new Error('output upload refused: the upload host is on a private network');
	}
}
