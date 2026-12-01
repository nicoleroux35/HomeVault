/**
 * passkey — the browser half of the WebAuthn ceremonies.
 *
 * The Screen contract is a small set of codes, never the browser's own message:
 * `DOMException.message` is English and names WebAuthn internals
 * ("The relying party ID is not a registrable domain suffix of, nor equal to the
 * current domain…"), and it used to be printed verbatim in the Passkeys card.
 */
import { describe, expect, it } from 'vitest';
import { ceremonyError } from '$lib/stores/passkey';

function domError(name: string, message = 'internal detail'): Error {
  return Object.assign(new Error(message), { name });
}

describe('passkey — ceremony failures become stable codes', () => {
  it('treats a cancelled or unanswered prompt as cancelled', () => {
    expect(ceremonyError(domError('NotAllowedError'))).toBe('cancelled');
  });

  it('names the address mismatch instead of leaking the RP-ID sentence', () => {
    const raw = domError(
      'SecurityError',
      'The relying party ID is not a registrable domain suffix of, nor equal to the current domain.',
    );
    expect(ceremonyError(raw)).toBe('origin-mismatch');
    expect(ceremonyError(raw)).not.toMatch(/registrable domain/i);
  });

  it('maps a browser without WebAuthn support', () => {
    expect(ceremonyError(domError('NotSupportedError'))).toBe('unsupported');
  });

  it('maps an authenticator that already holds the credential', () => {
    expect(ceremonyError(domError('InvalidStateError'))).toBe('already-registered');
  });

  it('falls back to a generic code, never the raw message', () => {
    expect(ceremonyError(domError('UnknownError', 'something internal'))).toBe('ceremony-failed');
    expect(ceremonyError(undefined)).toBe('ceremony-failed');
    expect(ceremonyError(null)).toBe('ceremony-failed');
  });
});
