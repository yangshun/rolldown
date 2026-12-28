import defer * as lazy from './lazy.js';
import * as other from './other.js';

export const lazyNamespace = () => lazy.ns;
export const eagerNamespace = other.ns;
