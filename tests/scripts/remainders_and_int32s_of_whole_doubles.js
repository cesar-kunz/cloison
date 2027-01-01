// `%` of whole numbers past int32 is an integer remainder, and the bitwise
// operators convert a double in place: their results interpreted and
// compiled, for whole and other doubles, every sign and the edges, against
// the definitions worked out in BigInts (ECMA-262 6.1.6.1.6, 7.1.6).
// expect: NaN,0,0,0,1,1,5,-1294967295,1705032706,-647483648,1500000000,0,-1294967296,NaN,NaN,0,-1294967296|0,-1294967293,4,-1294967296,1500000000,3,1|abcdefghij|100,100,100,100,100,100,100,100,100|0 wrong
const out = [];
const edges = [0, 1, 7, 1e6, 2 ** 31 - 1, 2 ** 31, 2 ** 32, 2 ** 32 + 5, 3e9, 2 ** 53 - 1, 2 ** 53,
    2 ** 63, 2 ** 63 + 2048, 1e21, 1e300, 0.5, 3e9 + 0.5, 5e-324, Infinity, NaN];
const values = edges.concat(edges.map(x => -x));
const whole = Number.isInteger;

function remainder(n, d) {
    if (n !== n || d !== d || n === Infinity || n === -Infinity || d === 0) return NaN;
    if (d === Infinity || d === -Infinity || n === 0) return n;
    // (Each times 2^k: whole. Then both times the larger of the two powers;
    // the result is a double, so each halving is exact.)
    const scaled = x => {
        let k = 0;
        while (!whole(x)) x *= 2, k++;
        return [BigInt(x), k];
    };
    const [a, j] = scaled(n), [b, k] = scaled(d);
    let e = Math.max(j, k), r = (a << BigInt(e - j)) % (b << BigInt(e - k));
    if (r === 0n) return n < 0 ? -0 : 0;
    for (r = Number(r); e > 0; e--) r /= 2;
    return r;
}
const int32 = x => whole(Math.trunc(x)) ? Number(BigInt.asIntN(32, BigInt(Math.trunc(x)))) : 0;

const ops = {
    "%": [(a, b) => a % b, remainder],
    "&": [(a, b) => a & b, (a, b) => Number(BigInt(int32(a)) & BigInt(int32(b)))],
    "|": [(a, b) => a | b, (a, b) => Number(BigInt(int32(a)) | BigInt(int32(b)))],
    "^": [(a, b) => a ^ b, (a, b) => Number(BigInt(int32(a)) ^ BigInt(int32(b)))],
    "<<": [(a, b) => a << b, (a, b) => Number(BigInt.asIntN(32, BigInt(int32(a)) << BigInt(int32(b) & 31)))],
    ">>": [(a, b) => a >> b, (a, b) => Number(BigInt(int32(a)) >> BigInt(int32(b) & 31))],
    ">>>": [(a, b) => a >>> b, (a, b) => Number(BigInt.asUintN(32, BigInt(int32(a))) >> BigInt(int32(b) & 31))],
};
const wants = {};
for (const op in ops) wants[op] = values.map(a => values.map(b => ops[op][1](a, b)));
let bad = 0;
const check = (r, want, what) => {
    if (!Object.is(r, want) && bad++ < 10) out.push(`${what()}: ${r}, not ${want}`);
};
for (let round = 0; round < 3; round++)
    for (const op in ops)
        for (let i = 0; i < values.length; i++)
            for (let j = 0; j < values.length; j++)
                check(ops[op][0](values[i], values[j]), wants[op][i][j], () => `${values[i]} ${op} ${values[j]}`);

// By a constant, their own instructions.
const constants = {
    "% 7": [a => a % 7, a => remainder(a, 7)],
    "% -1000000": [a => a % -1000000, a => remainder(a, -1000000)],
    "% -1": [a => a % -1, a => remainder(a, -1)],
    "% 0": [a => a % 0, a => NaN],
    "& 255": [a => a & 255, a => Number(BigInt(int32(a)) & 255n)],
    "| 0": [a => a | 0, int32],
    "^ 7": [a => a ^ 7, a => Number(BigInt(int32(a)) ^ 7n)],
    "<< 3": [a => a << 3, a => Number(BigInt.asIntN(32, BigInt(int32(a)) << 3n))],
    ">> 3": [a => a >> 3, a => Number(BigInt(int32(a)) >> 3n)],
    ">>> 0": [a => a >>> 0, a => Number(BigInt.asUintN(32, BigInt(int32(a))))],
    "~": [a => ~a, a => -1 - int32(a)],
};
for (const op in constants) {
    const want = values.map(constants[op][1]);
    for (let round = 0; round < 50; round++)
        for (let i = 0; i < values.length; i++) check(constants[op][0](values[i]), want[i], () => `${values[i]} ${op}`);
}

// Other operands: primitives, strings, objects converted once and in
// order, BigInts, and what throws.
const log = [];
const o = (name, v) => ({ valueOf() { log.push(name); return v; } });
function others(u, n, t, s) {
    return [u % 7, u | 0, n % 7, n | 0, t % 7, t | 1, s % 7, s | 0, s << 1, s >> 1, s >>> 1, s & 6, s ^ 1, u % s, s % u, s & n, t ^ s];
}
for (let i = 0; i < 100; i++) others(undefined, null, true, "3000000001");
out.push(others(undefined, null, true, "3000000001").join());
function objects() {
    return [o("a", 3e9) % o("b", 1e6), o("c", 3e9 + 1) | o("d", 2), o("e", 3e9) % 7, o("f", 3e9) | 0, o("g", 3e9) >>> 1, o("h", 8n) % o("i", 5n), o("j", 9n) & 3n].join();
}
let r;
for (let i = 0; i < 100; i++) log.length = 0, r = objects();
out.push(r, log.join(""));
const threw = [];
for (const f of [a => a % 7, a => a | 0, a => a & 1, a => a << 1, a => a >> 1, a => a >>> 1, a => a ^ 1, a => a % 3e9, a => 3e9 % a]) {
    let n = 0;
    for (let i = 0; i < 50; i++) for (const v of [1n, Symbol()]) try { f(v) } catch (e) { n += e instanceof TypeError }
    threw.push(n);
}
out.push(threw.join(), bad + " wrong");
out.join("|");
