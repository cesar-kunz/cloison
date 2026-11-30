// An agent's `$262.agent.report` string reaches `getReport` as it was,
// its code units unchanged: a lone surrogate isn't U+FFFD.
// expect: 1 d800 2 dfff,61
$262.agent.start(`$262.agent.receiveBroadcast(function () {
  $262.agent.report("\\uD800");
  $262.agent.report("\\uDFFFa");
  $262.agent.leaving();
});`);
$262.agent.broadcast(new SharedArrayBuffer(4));
var rs = [], r;
while (rs.length < 2) if ((r = $262.agent.getReport()) !== null) rs.push(r); else $262.agent.sleep(1);
[rs[0].length, rs[0].charCodeAt(0).toString(16), rs[1].length, rs[1].charCodeAt(0).toString(16) + "," + rs[1].charCodeAt(1).toString(16)].join(" ")
