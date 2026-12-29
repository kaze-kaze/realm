"""Failover with an avoid list. Usage: scen_avoid.py [case-id-prefix ...]"""
import os
import sys
import threading
import time
import traceback

import scen_fo
from lab import *
from scen_fo import Case, FAST, R, gap, reset_faults, stray
from scen_multi import chain  # also names the peers beyond a, b, x

# y: fourth landing; m, n: the two relays behind the entry of AV-07
EXTRA = {"y": 14, "m": 21, "n": 22}
R2 = f"{ip4('r')}:6001"
V321 = os.environ.get("REALM_V321", f"{BIN}/realm-v321")

TTL = 60  # AVOID_TTL of realm
# The bounds below are what the design promises plus this: a hosted runner has a few
# shared cores, and stalls of some hundred ms do happen on it.
SLACK = 1.0
# Around a logged switch, sessions may still end on either side: a request in flight, and
# the time a log line needs to get here.
EDGE, SETTLE = 0.3, 0.5
# udp_timeout of the relays, in seconds: short, so that a quiet client is a new session next time
UDP_IDLE = 2

CASES = {}


def case(fn):
    CASES[fn.__name__.replace("_", "-", 1)] = fn
    return fn


def peer(ns, port=5000):
    return f"{ip4(ns)}:{port}"


def list_text(number, peers):
    return f"v1 {number}\n" + "".join(f"{p}\n" for p in peers)


class AvoidList:
    """The avoid list of one relay. Every write replaces the file and changes the number."""

    def __init__(self, name):
        os.makedirs(OUT, exist_ok=True)
        self.path = f"{OUT}/avoid-{name}"
        if os.path.exists(self.path):
            os.remove(self.path)
        self.number = int(time.time())
        self.peers = ()
        self.lock = threading.Lock()
        self.halt = threading.Event()
        self.keeper = None

    def write(self, *peers, age=0):
        """Returns the wall time, taken right before the list is in place. `age`: pretend it is that old."""
        with self.lock:
            self.peers = peers
            return self._put(age)

    def _put(self, age=0):
        self.number += 1
        tmp = self.path + ".tmp"
        with open(tmp, "w") as f:
            f.write(list_text(self.number, self.peers))
        now = time.time()
        os.utime(tmp, (now - age, now - age))
        os.replace(tmp, self.path)
        return now

    def keep(self, every=2):
        """Renew the list in the background, as its writer does, until `stop`."""

        def run():
            while not self.halt.wait(every):
                with self.lock:
                    self._put()

        self.keeper = threading.Thread(target=run, daemon=True)
        self.keeper.start()

    def stop(self):
        """No renewal once this has returned."""
        self.halt.set()
        if self.keeper:
            self.keeper.join()


class Relay:
    def __init__(self, name, conf, **kw):
        self.proc = realm(conf, name=name, **kw)

    def ev(self, proto=None, kind=None, since=0.0):
        return [e for e in events(self.proc, since) if (not proto or e[1] == proto) and (not kind or e[2] == kind)]

    def switches(self, proto):
        return [e[0] for e in self.ev(proto, "switch")]

    def wait(self, kinds, n, since=0.0, timeout=10):
        """Until `n` lines of these kinds are logged and in effect."""
        end = time.time() + timeout
        while len([e for e in self.ev(since=since) if e[2] in kinds]) < n:
            if time.time() > end:
                raise RuntimeError(f"{timeout} 秒内日志里没等到 {n} 条 {kinds}：{[e[3] for e in self.ev()]}")
            time.sleep(0.05)
        time.sleep(SETTLE)

    def rounds(self, proto):
        """Probe rounds, from the debug log: (wall time, ["Ok", "Fail", ..])."""
        lines = self.proc.grep(f"[failover][{proto}]", " probe: [")
        return [(t, x.rsplit("[", 1)[1].rstrip("]").split(", ")) for t, x in lines]


class AvoidCase(Case):
    """A case with any number of relays and avoid lists. Its clock starts with `begin`."""

    def __init__(self, start=("a", "b")):
        sh("pkill -9 -x fot; pkill -9 -f realm-", check=False)
        reset_faults()
        time.sleep(0.2)
        self.back = {ns: backend(ns, scen_fo.TAG[ns]) for ns in start}
        self.relays, self.lists = [], []
        self.marks, self.bg = {}, {}
        self.t0 = time.time()

    def avoid(self, name):
        self.lists.append(AvoidList(name))
        return self.lists[-1]

    def relay(self, name, conf, **kw):
        self.relays.append(Relay(name, conf, **kw))
        return self.relays[-1]

    def begin(self, warm=1.6):
        time.sleep(warm)
        self.t0 = time.time()

    def clients(self, secs, target=R, name="", rate=200):
        """New sessions only, at a steady rate: short connections, and udp clients that speak every
        5 s while the relay forgets them after UDP_IDLE, so that each datagram opens a session."""
        self.run(name + "tcp", f"churn target={target} conns=16 rate={rate} secs={secs} timeout=3000")
        self.run(name + "udp", f"udp target={target} socks=150 pps=30 secs={secs} spread=5000")

    def close(self):
        """Whether every relay lived to the end."""
        alive = all(x.proc.alive() for x in self.relays)
        for x in self.lists:
            x.stop()
        for x in self.relays:
            x.proc.kill()
        for b in self.back.values():
            b.kill()
        reset_faults()
        return alive

    def log(self, relay):
        return [f"{e[0] - self.t0:.2f}s {e[3]}" for e in relay.ev()]


def went(res, since=0.0, until=None):
    """Where the sessions answered between two wall times went: {tag: count}."""
    return count(res, rel_ms(res, since), 1e18 if until is None else rel_ms(res, until))["ok"]


def prompt(p):
    """Longest time from writing a list to acting on it: the next round starts within `interval`."""
    return p["interval"] + p["timeout"] + SLACK


# ---------------------------------------------------------------- cases


@case
def av01_avoid_primary():
    """the primary gets on the list and off again: only new sessions move"""
    c = AvoidCase()
    lst = c.avoid("av01")
    r = c.relay("av01", fo_conf(**FAST, udp_send="hc:", udp_timeout=UDP_IDLE, avoid=lst.path))
    c.begin()
    c.clients(17)
    c.run("hold", f"hold target={R} conns=50 secs=17 interval=250 ramp=500")
    c.run("long", f"udp target={R} socks=20 pps=200 secs=17 spread=500")
    c.at(4)
    on = lst.write(peer("a"))
    lst.keep()
    # sessions opened on the backup have to stay there when the primary is back
    c.at(6.5)
    c.run("hold_b", f"hold target={R} conns=30 secs=10 interval=250 ramp=300")
    c.run("long_b", f"udp target={R} socks=10 pps=100 secs=10 spread=300")
    c.at(7.5)
    lst.write()
    tcp, udp, hold, long, hold_b, long_b = (c.res(k) for k in ("tcp", "udp", "hold", "long", "hold_b", "long_b"))
    alive = c.close()
    ok = alive and tcp["total_err"] == 0 and not r.ev(kind="down")
    rows = []
    for proto, res in (("tcp", tcp), ("udp", udp)):
        ch, sw = chain(r, proto), r.switches(proto)
        if ch != ["0>1", "1>0"]:
            ok = False
            rows.append(f"{proto.upper()} 切换序列 {ch}")
            continue
        delay, back = sw[0] - on, sw[1] - sw[0]
        ph = (went(res, 0, sw[0] - EDGE), went(res, sw[0] + SETTLE, sw[1] - EDGE), went(res, sw[1] + SETTLE))
        ok = ok and [set(x) for x in ph] == [{"A"}, {"B"}, {"A"}]
        # 0.1: the two times come from log lines read through a pipe
        ok = ok and delay <= prompt(FAST) and FAST["hold"] - 0.1 <= back <= FAST["hold"] + prompt(FAST)
        rows.append(f"{proto.upper()} 写名单后 {delay:.2f}s 切走、再过 {back:.2f}s 切回，新会话 前 {ph[0]} / 避开时 {ph[1]} / 切回后 {ph[2]}")
    for h, u, tag in ((hold, long, "A"), (hold_b, long_b, "B")):
        ok = ok and h["died"] == 0 and h["total_err"] == 0 and h["tag_changed"] == 0 and set(went(h)) == {tag}
        ok = ok and set(u["tag_seqs"]) == {tag} and u["total_ok"] == u["sent"]
    record(
        "AV-01", "主进了避开名单，随后又移出", "PASS" if ok else "FAIL",
        f"写名单后一轮探测内（≤ {prompt(FAST):.1f}s，含 {SLACK:.0f}s 余量）新 TCP、新 UDP 全走备；移出后满 hold={FAST['hold']}s 切回；"
        "已有的长连接和 UDP 会话两次都不搬、不断、不丢包",
        "；".join(rows) + f"；新建 TCP 失败 {tcp['total_err']}/{tcp['sent']}；"
        + "；".join(
            f"{n}上的长连接 {h['opened']} 条：断 {h['died']}、换后端 {h['tag_changed']}、分布 {went(h)}，UDP 会话 {u['tag_seqs']} 送达 {u['total_ok']}/{u['sent']}"
            for n, h, u in (("主", hold, long), ("备", hold_b, long_b))
        ),
        {"events": c.log(r), "tcp": went(tcp), "udp": went(udp)},
    )


@case
def av02_clean_peer_dies():
    """the only peer off the list dies; next to it v3.2.1 without a list loses its primary"""
    if not os.path.exists(V321):
        raise RuntimeError(f"缺少对照用的程序 {V321}")
    # a hold that is far from over: a peer that is down must not wait for it
    conf = dict(FAST, hold=30)
    took = {"new": [], "old": []}  # per run: tcp gap, udp gap, tcp switch, udp switch, in seconds
    ok, notes, log = True, [], []
    for i in range(5):
        # both at the same time, each with its own landings: the same runner, the same load
        c = AvoidCase(("a", "b", "x", "y"))
        lst = c.avoid("av02")
        relays = {
            "new": c.relay("av02", fo_conf(**conf, udp_send="hc:", avoid=lst.path)),
            "old": c.relay(
                "av02-v321", fo_conf(**conf, peers=("x", "y"), listen="0.0.0.0:6001", udp_send="hc:"), binary=V321
            ),
        }
        c.begin()
        lst.write(peer("a"))
        relays["new"].wait(["switch"], 2)
        for name, target in (("new", R), ("old", R2)):
            c.run(name + "tcp", f"churn target={target} conns=16 rate=200 secs=6 timeout=8000")
            c.run(name + "udp", f"udp target={target} socks=20 pps=200 secs=6 spread=500 drain=1000")
        time.sleep(2.5)
        for name, ns in (("new", "b"), ("old", "x")):
            c.mark(name)
            c.kill(ns)
        res = {k: c.res(k) for k in c.bg}
        alive = c.close()
        for name, frm, to in (("new", "B", "A"), ("old", "C", "D")):
            r, kill = relays[name], c.marks[name]
            tcp, udp = res[name + "tcp"], res[name + "udp"]
            gaps = [gap(x, kill, frm, to)[0] for x in (tcp, udp)]
            sw = [[t - kill for t in r.switches(p) if t >= kill] for p in ("tcp", "udp")]
            if None in gaps or not all(sw):
                ok = False
                notes.append(f"第 {i + 1} 次 {name} 没有恢复：中断 {gaps}，切换 {sw}")
                continue
            took[name].append([gaps[0] / 1000, gaps[1] / 1000, sw[0][0], sw[1][0]])
            # requests in flight die with their backend: at most one per connection
            fine = alive and stray(tcp, [kill]) == 0 and tcp["total_err"] <= 16 and set(udp["tag_seqs"]) == {frm + to}
            if name == "new":
                fine = fine and chain(r, "tcp") == chain(r, "udp") == ["0>1", "1>0"]
                # the primary took over while it was still on the list
                fine = fine and len(r.ev(kind="avoided")) == 2 and not r.ev(kind="unavoided") and not r.ev(kind="expired")
            if not fine:
                ok = False
                notes.append(f"第 {i + 1} 次 {name}：TCP 失败 {tcp['total_err']}（{tcp['first_errs'][:2]}），UDP 路径 {udp['tag_seqs']}，事件 {c.log(r)}")
            log.append([name, i + 1] + c.log(r))
    worst = {k: [round(max(x), 2) for x in zip(*v)] or None for k, v in took.items()}
    ok = ok and all(len(v) == 5 for v in took.values())
    # a probe round of one relay may start up to an interval (0.5 s) later than that of the other
    ok = ok and all(n <= o + 1.0 for n, o in zip(worst["new"], worst["old"]))
    names = ("TCP 中断", "UDP 中断", "TCP 切换", "UDP 切换")
    show = lambda v: "、".join(f"{n} {x}s" for n, x in zip(names, v or ())) or "无数据"
    record(
        "AV-02", "主被避开、流量在备上时备被杀；对照：v3.2.1 没有名单，主被杀（各 5 次取最差）", "PASS" if ok else "FAIL",
        "被避开的主立刻接手（不等 hold=30s，接手时仍在名单上）；四项用时的最差值都不比对照组慢 1 秒以上；故障瞬间之外新建 TCP 0 失败",
        f"新版：{show(worst['new'])}；对照：{show(worst['old'])}" + "".join("；" + x for x in notes),
        {"runs": took, "events": log},
    )


@case
def av03_writer_stops():
    """the list is no longer renewed: long after the switch, and right after it"""
    late = dict(FAST, hold=80)
    c = AvoidCase()
    la, lb = c.avoid("av03a"), c.avoid("av03b")
    a = c.relay("av03a", fo_conf(**FAST, udp_send="hc:", udp_timeout=UDP_IDLE, avoid=la.path))
    b = c.relay("av03b", fo_conf(**late, listen="0.0.0.0:6001", udp_send="hc:", udp_timeout=UDP_IDLE, avoid=lb.path))
    c.begin()
    # b switches at 1..2.8 s and goes back 80..81.8 s later
    c.clients(88, R, "a", rate=50)
    c.clients(88, R2, "b", rate=50)
    c.at(1)
    la.write(peer("a"))
    la.keep()
    b_last = lb.write(peer("a"))
    c.at(9)
    la.stop()
    a_last = la.write(peer("a"))
    res = {k: c.res(k) for k in c.bg}
    alive = c.close()
    # one round to read the last number, one to find it too old
    lapse = TTL + 2 * (FAST["interval"] + FAST["timeout"]) + SLACK

    def judge(sid, title, r, name, last, hold, expect, back_ok):
        ok, rows = alive and res[name + "tcp"]["total_err"] == 0, []
        for proto in ("tcp", "udp"):
            ch, sw, gone = chain(r, proto), r.switches(proto), [e[0] for e in r.ev(proto, "expired")]
            if ch != ["0>1", "1>0"] or len(gone) != 1:
                ok = False
                rows.append(f"{proto.upper()} 切换序列 {ch}，过期 {len(gone)} 次")
                continue
            during, after = went(res[name + proto], sw[0] + SETTLE, sw[1] - EDGE), went(res[name + proto], sw[1] + SETTLE)
            ok = ok and TTL - 0.1 <= gone[0] - last <= lapse and sw[1] - sw[0] >= hold - 0.1 and back_ok(sw)
            ok = ok and set(during) == {"B"} and set(after) == {"A"}
            rows.append(
                f"{proto.upper()} 最后一次写之后 {gone[0] - last:.2f}s 过期、{sw[1] - last:.2f}s 回主（距切走 {sw[1] - sw[0]:.2f}s），"
                f"新会话 切走期间 {during} / 回主后 {after}"
            )
        record(sid, title, "PASS" if ok else "FAIL", expect, "；".join(rows), {"events": c.log(r)})

    judge(
        "AV-03a", "切走已满 hold 后名单停止更新", a, "a", a_last, FAST["hold"],
        f"从最后一次写算，60 秒加最多两轮探测内（≤ {lapse:.1f}s，含 {SLACK:.0f}s 余量）名单过期并回到主；不提前",
        lambda sw: TTL - 0.1 <= sw[1] - a_last <= lapse,
    )
    judge(
        "AV-03b", "刚切走名单就停止更新（hold = 80s）", b, "b", b_last, late["hold"],
        f"同样时间内（≤ {lapse:.1f}s）名单过期，但满 hold 才回主",
        lambda sw: sw[1] - sw[0] <= late["hold"] + prompt(late),
    )


@case
def av04_restart():
    """start with a list from 20 s and from 90 s ago, sessions come before the first probe round is over"""
    c = AvoidCase()
    # the first round takes 2 s, both peers are fine
    for ns in ("a", "b"):
        ctl(ns, "health.delay=2000", "hudp.delay=2000")
    plan = ((20, R, "0.0.0.0:6000", "B"), (90, R2, "0.0.0.0:6001", "A"))
    c.begin(0)
    for age, target, _listen, _tag in plan:
        # clients that are already knocking: the first session begins as soon as the relay listens
        c.run(f"tcp{age}", f"churn target={target} conns=8 rate=200 secs=7 timeout=3000")
        c.run(f"udp{age}", f"udp target={target} socks=20 pps=200 secs=7 spread=100")
    c.at(0.5)
    relays = {}
    for age, _target, listen, _tag in plan:
        lst = c.avoid(f"av04-{age}")
        lst.write(peer("a"), age=age)
        conf = fo_conf(listen=listen, probe_port=5001, tcp_send="ping", tcp_expect="OK", udp_send="hc:", timeout=2.9, avoid=lst.path)
        relays[age] = c.relay(f"av04-{age}", conf, level="debug")
    res = {k: c.res(k) for k in c.bg}
    alive = c.close()
    ok, rows, log = alive, [], {}
    for age, _target, _listen, tag in plan:
        r = relays[age]
        log[age] = c.log(r)
        # with a valid list each protocol reports it once at startup; nothing ever switches
        ok = ok and [e[2] for e in r.ev()] == (["avoided"] * 2 if age == 20 else [])
        tcp, udp = res[f"tcp{age}"], res[f"udp{age}"]
        # refused before the relay listened, nothing after that
        ok = ok and tcp["total_err"] == tcp["err"]["refused"] and set(udp["tag_seqs"]) == {tag}
        for proto, x in (("tcp", tcp), ("udp", udp)):
            rounds = r.rounds(proto)
            if not rounds:
                ok = False
                rows.append(f"{age} 秒前的名单 {proto.upper()} 没有探测日志")
                continue
            early, total = went(x, 0, rounds[0][0] - EDGE), went(x)
            # at 200 a second there are some 300; 20 are enough to say that they came before the round ended
            ok = ok and rounds[0][1] == ["Ok", "Ok"] and set(early) == set(total) == {tag} and early[tag] >= 20
            rows.append(f"{age} 秒前的名单 {proto.upper()} 第一轮探测结束前 {early}，全程 {total}")
    record(
        "AV-04", "带着旧名单重启，第一轮探测（2 秒）结束前就有新会话", "PASS" if ok else "FAIL",
        "监听后的第一条 TCP、第一个 UDP 起：名单是 20 秒前写的，全走备；90 秒前写的，当没有名单，全走主；都不发生切换",
        "；".join(rows),
        {"events": log},
    )


def balanced(name):
    c = AvoidCase(("a", "b", "x"))
    lst = c.avoid(name)
    conf = fo_conf(
        **FAST, peers=("a", "b", "x"), udp_send="hc:", udp_timeout=UDP_IDLE,
        extra='balance = "roundrobin: 5, 1, 0"', avoid=lst.path,
    )
    r = c.relay(name, conf)
    c.begin()
    return c, lst, r


def spread():
    """Where 600 new connections and then 120 new udp sessions go. One after the other: both protocols
    draw from the same balancer, side by side each would only see a part of its sequence."""
    tcp = tool("c", f"churn target={R} conns=6 rate=300 secs=2 timeout=3000")
    udp = tool("c", f"udp target={R} socks=120 pps=240 secs=1 spread=500 drain=500")
    # sessions of the last call have to be gone: a client port that comes up again would find its old one
    time.sleep(UDP_IDLE)
    return went(tcp), udp["tag_seqs"], tcp["total_err"]


def five_to_one(d):
    """The balancer is exact, a window cuts through its cycle of 6: 2 sessions off, or 2% of them."""
    n = sum(d.values())
    return set(d) == {"A", "B"} and abs(d["B"] - n / 6) <= max(2, 0.02 * n)


@case
def av05_balance_some_avoided():
    """weights 5, 1, 0: avoid the first, the first two, nobody"""
    c, lst, r = balanced("av05")
    ok, rows, before = True, [], set()
    for title, names, tag in (
        ("没有名单", "", None),
        ("避开第一台", "a", "B"),
        ("避开前两台", "ab", "C"),
        ("名单清空", "", None),
    ):
        if title != "没有名单":
            t = lst.write(*[peer(ns) for ns in names])
            r.wait(["avoided", "unavoided"], 2 * len(before ^ set(names)), since=t)
            before = set(names)
        tcp, udp, err = spread()
        ok = ok and err == 0 and all(set(d) == {tag} if tag else five_to_one(d) for d in (tcp, udp))
        rows.append(f"{title}：TCP {tcp}、UDP {udp}")
    alive = c.close()
    ok = ok and alive and not r.ev(kind="down")
    record(
        "AV-05", "均衡 5:1:0，避开第一台、避开前两台、再清空名单", "PASS" if ok else "FAIL",
        "被避开的 0 条新会话：避开第一台时全到第二台，避开前两台时全到权重 0 的第三台；清空后恢复 5:1",
        "；".join(rows),
        {"events": c.log(r)},
    )


@case
def av06_balance_all_avoided():
    """weights 5, 1, 0 with all three on the list: as if there was none"""
    c, lst, r = balanced("av06")
    none = spread()
    t = lst.write(*[peer(ns) for ns in "abx"])
    r.wait(["avoided"], 6, since=t)
    all_ = spread()
    alive = c.close()
    ok = alive and not r.ev(kind="down") and all(five_to_one(d) for x in (none, all_) for d in x[:2])
    ok = ok and none[2] == all_[2] == 0
    record(
        "AV-06", "均衡 5:1:0，三台都在名单里", "PASS" if ok else "FAIL",
        "分布和没有名单时一样：5:1:0",
        f"没有名单：TCP {none[0]}、UDP {none[1]}；三台都避开：TCP {all_[0]}、UDP {all_[1]}",
        {"events": c.log(r)},
    )


def two_hops(sid, title, expect, partial):
    """client - entry r (1:1 over m and n) - landing a, or b as its backup. Default timing."""
    probe = dict(tcp_send="ping", tcp_expect="OK", udp_send="hc:", udp_timeout=UDP_IDLE)
    c = AvoidCase()
    lists = {}
    for ns in ("m", "n"):
        lists[ns] = c.avoid(f"av07-{ns}")
        data = fo_conf(**probe, probe_port=5001, avoid=lists[ns].path)
        # the entry probes the landing through this one, the way the data takes
        health = fo_conf(**probe, listen="0.0.0.0:6001", port=5001, avoid=lists[ns].path)
        c.relay(f"av07-{ns}", data + health[health.index("[[endpoints]]"):], ns=ns)
    lists["r"] = c.avoid("av07-r")
    conf = fo_conf(
        **probe, peers=("m", "n"), port=6000, probe_port=6001, extra='balance = "roundrobin: 1, 1"', avoid=lists["r"].path
    )
    entry = c.relay("av07-r", conf)
    c.begin(3)
    c.clients(20, rate=100)
    c.at(4)
    landing = (peer("a"), peer("a", 5001))
    on = lists["m"].write(*landing)
    if partial:
        on = lists["r"].write(peer("n", 6000))
    else:
        on = lists["n"].write(*landing)
    res = {k: c.res(k) for k in ("tcp", "udp")}
    alive = c.close()
    m, n, _ = c.relays
    ok, rows = alive and res["tcp"]["total_err"] == 0 and not any(x.ev(kind="down") for x in c.relays), []
    # data and health endpoint, tcp and udp; the entry has one endpoint
    ok = ok and [len(x.ev(kind="switch")) for x in (m, n)] == ([4, 0] if partial else [4, 4])
    ok = ok and len(entry.ev(kind="avoided")) == (2 if partial else 0)
    for proto, x in res.items():
        before, after, last = went(x, 0, on - EDGE), went(x, on + 10), last_ok(x, "A")
        ok = ok and set(before) == {"A"} and set(after) == {"B"}
        rows.append(
            f"{proto.upper()} 写名单前 {before}，10 秒后 {after}，最后一个走主落地的在写名单后 "
            + ("—" if last is None else f"{(last - rel_ms(x, on)) / 1000:.1f}s")
        )
    record(
        sid, title, "PASS" if ok else "FAIL", expect,
        "；".join(rows) + f"；新建 TCP 失败 {res['tcp']['total_err']}/{res['tcp']['sent']}；入口日志 {[e[3] for e in entry.ev()] or '无'}",
        {"m": c.log(m), "n": c.log(n), "entry": c.log(entry)},
    )


@case
def av07_two_hops():
    """entry, two relays, two landings: one way out for everybody"""
    two_hops(
        "AV-07a", "一个入口、两台中转、两个落地：两台中转同时避开主落地（默认参数）",
        "两台都没有近期切换：写名单 10 秒后，经入口的新会话只有备用落地一个出口；入口没有把中转判成 down", False,
    )
    two_hops(
        "AV-07b", "只有第一台中转收到名单，入口改为避开第二台中转",
        "写名单 10 秒后，经入口的新会话仍只有备用落地一个出口；第二台中转自己不切；入口没有把中转判成 down", True,
    )


def lose_one_round(r, ns):
    """Leave the probes of `ns` unanswered for one round of both protocols. Rounds start every second and
    give up after 0.5 s, so begin half way before the next one and end before the one after it."""
    seen = len(r.rounds("udp"))
    end = time.time() + 5
    while len(r.rounds("udp")) == seen:
        if time.time() > end:
            raise RuntimeError("5 秒没有新的一轮探测")
        time.sleep(0.05)
    time.sleep(0.45)
    ctl(ns, "health.mode=mute", "hudp.mode=mute")
    time.sleep(1.1)
    ctl(ns, "health.mode=ok", "hudp.mode=ok")


@case
def av08_backup_loses_probes():
    """now and then the backup misses one probe, the avoided primary none"""
    # a third of the default numbers: one loss every 7 s stands for one every 20 s
    third = dict(interval=1, timeout=0.5, rise=5, hold=10)
    c = AvoidCase()
    lst = c.avoid("av08")
    conf = fo_conf(
        **third, probe_port=5001, tcp_send="ping", tcp_expect="OK", udp_send="hc:", udp_timeout=UDP_IDLE, avoid=lst.path
    )
    r = c.relay("av08", conf, level="debug")
    c.begin()
    c.clients(80, rate=40)
    c.at(1)
    lst.write(peer("a"))
    lst.keep()
    # the switch comes within 2.5 s and hold ends 10 s later: from here on nothing but the list keeps A away
    for i in range(9):
        c.at(15 + 7 * i)
        lose_one_round(r, "b")
    res = {k: c.res(k) for k in ("tcp", "udp")}
    alive = c.close()
    ok, rows = alive and res["tcp"]["total_err"] == 0 and not r.ev(kind="down"), []
    for proto, x in res.items():
        ch, sw = chain(r, proto), r.switches(proto)
        if ch != ["0>1"]:
            ok = False
            rows.append(f"{proto.upper()} 切换序列 {ch}")
            continue
        lost = [t for t, one in r.rounds(proto) if one == ["Ok", "Fail"] and t > sw[0] + third["hold"]]
        after = went(x, sw[0] + SETTLE)
        # without lost probes this proves nothing. A stall of the runner can make a window miss its round
        ok = ok and len(lost) >= 7 and set(after) == {"B"}
        rows.append(f"{proto.upper()} 备丢了 {len(lost)} 次探测（主同轮正常），切走之后再切换 0 次，新会话 {after}")
    record(
        "AV-08", "主被避开、hold 已过，备每 7 秒丢一次探测（默认参数的 1/3，相当于每 20 秒一次）", "PASS" if ok else "FAIL",
        "单次失败不到 fall：0 次切换，没有新会话去主",
        "；".join(rows) + f"；新建 TCP 失败 {res['tcp']['total_err']}/{res['tcp']['sent']}",
        {"events": c.log(r)},
    )


if __name__ == "__main__":
    want = sys.argv[1:]
    net_up(EXTRA)
    for name, fn in CASES.items():
        if want and not any(name.startswith(w) for w in want):
            continue
        t = time.time()
        try:
            fn()
        except Exception as e:
            traceback.print_exc()
            record(name, fn.__doc__ or name, "FAIL", "-", f"脚本异常: {e}")
        print(f"    ({name}: {time.time() - t:.0f}s)", flush=True)
    save("avoid" + ("-" + "-".join(want) if want else ""))
    net_down()
    bad = [r["id"] for r in RESULTS if r["status"] == "FAIL"]
    print("FAILED:", bad if bad else "none")
