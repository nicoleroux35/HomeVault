/**
 * Shared theme controls — the behaviour every screen inherits.
 *
 * Snapshots pin the markup; these tests pin what the operator relies on:
 * labels wired to inputs, the required/error states, the native checkbox a
 * switch really is, the avatar cache-buster, and the accessible names.
 */
import { fireEvent, render } from '@testing-library/svelte';
import { describe, expect, it, vi } from 'vitest';

import Checkbox from '$lib/components/theme/Checkbox.svelte';
import Input from '$lib/components/theme/Input.svelte';
import Spinner from '$lib/components/theme/Spinner.svelte';
import Switch from '$lib/components/theme/Switch.svelte';
import Toggle from '$lib/components/theme/Toggle.svelte';
import UserAvatar from '$lib/components/theme/UserAvatar.svelte';

describe('Spinner', () => {
  it('renders an accessible, brand-coloured loader at the requested size', () => {
    const { container } = render(Spinner, { props: { size: 'lg', label: 'Chargement' } });

    const indicator = container.querySelector('[aria-label="Chargement"]') as HTMLElement;
    expect(indicator).toBeTruthy();
    expect(indicator.getAttribute('style')).toContain('width: 2rem');
    expect(indicator.getAttribute('style')).toContain('height: 2rem');
  });

  it('defaults to the medium size', () => {
    const { container } = render(Spinner, { props: { label: 'Loading' } });
    const indicator = container.querySelector('[aria-label="Loading"]') as HTMLElement;
    expect(indicator.getAttribute('style')).toContain('1.5rem');
  });
});

describe('UserAvatar', () => {
  it('builds the avatar URL and appends the seed cache-buster', () => {
    const { getByAltText } = render(UserAvatar, {
      props: { username: 'a b', size: 48, seed: 'seed/1' },
    });

    const img = getByAltText('a b') as HTMLImageElement;
    expect(img.getAttribute('src')).toContain('/users/a%20b/avatar.svg');
    expect(img.getAttribute('src')).toContain('size=48');
    expect(img.getAttribute('src')).toContain('_=seed%2F1');
    expect(img.getAttribute('width')).toBe('48');
  });

  it('falls back to a neutral inline SVG when the image fails', async () => {
    const { getByAltText } = render(UserAvatar, { props: { username: 'alice' } });
    const img = getByAltText('alice') as HTMLImageElement;

    await fireEvent.error(img);
    expect(img.src.startsWith('data:image/svg+xml')).toBe(true);
  });
});

describe('Input', () => {
  it('wires the label, required marker and error to the input', () => {
    const { getByLabelText, getByText, container } = render(Input, {
      props: {
        id: 'server-name',
        label: 'Server name',
        value: 'HomeVault',
        required: true,
        error: 'Name is required',
      },
    });

    const input = getByLabelText(/Server name/) as HTMLInputElement;
    expect(input.id).toBe('server-name');
    expect(input.value).toBe('HomeVault');
    expect(input.required).toBe(true);
    expect(getByText('*')).toBeTruthy();
    expect(getByText('Name is required')).toBeTruthy();
    expect(container.querySelector('.hv-form-error')).toBeTruthy();
  });

  it('shows the helper only when there is no error and forwards oninput', async () => {
    const oninput = vi.fn();
    const { getByLabelText, getByText, queryByText } = render(Input, {
      props: { id: 'email', label: 'Email', helper: 'Optional', oninput },
    });

    expect(getByText('Optional')).toBeTruthy();
    const input = getByLabelText('Email') as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'a@b.test' } });
    expect(oninput).toHaveBeenCalledOnce();
    expect(input.value).toBe('a@b.test');
    expect(queryByText('Optional')).toBeTruthy();
  });
});

describe('Switch', () => {
  it('is a native checkbox named by its label and reports the new state', async () => {
    const onchange = vi.fn();
    const { getByLabelText } = render(Switch, {
      props: { checked: false, label: 'Enable mDNS', onchange },
    });

    const input = getByLabelText('Enable mDNS') as HTMLInputElement;
    expect(input.type).toBe('checkbox');
    expect(input.checked).toBe(false);

    await fireEvent.click(input);
    expect(input.checked).toBe(true);
    expect(onchange).toHaveBeenCalledWith(true);
  });

  it('exposes an external accessible name and honours disabled', () => {
    const { container, getByRole } = render(Switch, {
      props: { ariaLabelledby: 'row-title', disabled: true },
    });
    const input = getByRole('checkbox') as HTMLInputElement;
    expect(input.getAttribute('aria-labelledby')).toBe('row-title');
    expect(input.disabled).toBe(true);
    expect(container.querySelector('.settings-toggle-label')).toBeTruthy();
  });
});

describe('Checkbox', () => {
  it('reports its checked state with the label wired in', async () => {
    const onchange = vi.fn();
    const { getByRole, getByText } = render(Checkbox, {
      props: { label: 'Agree', onchange },
    });

    expect(getByText('Agree')).toBeTruthy();
    const box = getByRole('checkbox');
    await fireEvent.click(box);
    expect(onchange).toHaveBeenCalledWith(true);
  });
});

describe('Toggle', () => {
  it('renders an accessible switch with its label and description', async () => {
    const { getByRole, getByText } = render(Toggle, {
      props: { label: 'Notifications', description: 'Send alerts' },
    });

    expect(getByText('Notifications')).toBeTruthy();
    expect(getByText('Send alerts')).toBeTruthy();
    const control = getByRole('switch');
    await fireEvent.click(control);
    expect(control.getAttribute('aria-checked')).toBe('true');
  });
});
