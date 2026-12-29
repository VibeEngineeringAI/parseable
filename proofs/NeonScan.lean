/-!
First-match correctness of `find_str_special` in `crates/parseable-json/src/strict.rs`
(aarch64/NEON path). Core Lean 4.37.1 only: `lean proofs/NeonScan.lean`.

Modelled, by hand, from the Rust source and the `wide` 1.8.0 NEON backend:
* `simd_lt | simd_eq | simd_eq` as 0xFF/0x00 lanes, `any` as an OR of 4 x 16 lanes;
* `to_bitmask` as select-bit, interleave and 16-bit horizontal add, then 4 masks joined
  in order with shifts of 16 and 32;
* the 64-byte loop, and the 8-byte SWAR scan of the first 64 bytes and of the tail.

Not proved: that rustc/LLVM/Forge output, or the NEON instructions, match this model. A slice
is a `List`, `u64` is a `Nat` with explicit wrapping, and `usize` overflow is ignored.
-/

namespace NeonScan

abbrev Byte := BitVec 8

/-- The specification: a quote, a backslash, or a raw control byte. -/
def special (b : Byte) : Bool := b.toNat < 0x20 || b == 0x22#8 || b == 0x5C#8

/-- The specification of a scan: index of the first special byte. -/
def first (l : List Byte) : Option Nat := l.findIdx? special

/-- A clean prefix only shifts the answer. -/
theorem first_skip {l : List Byte} (n : Nat) (hn : n ≤ l.length)
    (h : first (l.take n) = none) : first l = (first (l.drop n)).map (n + ·) := by
  have e : first l = first (l.take n ++ l.drop n) := by rw [List.take_append_drop]
  rw [e]
  unfold first at *
  rw [List.findIdx?_append, h, List.length_take, Nat.min_eq_left hn]
  simp [Nat.add_comm]

/-- A hit in a prefix is the answer. -/
theorem first_prefix {l : List Byte} {n k : Nat}
    (h : first (l.take n) = some k) : first l = some k := by
  have e : first l = first (l.take n ++ l.drop n) := by rw [List.take_append_drop]
  rw [e]
  unfold first at *
  rw [List.findIdx?_append, h]
  rfl

/-! ## Trailing zeros -/

/-- `trailing_zeros` of a `w`-bit value. -/
def ctz : Nat → Nat → Nat
  | 0, _ => 0
  | w + 1, m => if m % 2 = 1 then 0 else 1 + ctz w (m / 2)

/-- A mask with bit `i` set exactly when element `i` is true. -/
def mask : List Bool → Nat
  | [] => 0
  | b :: t => b.toNat + 2 * mask t

theorem mask_append (a b : List Bool) :
    mask (a ++ b) = mask a + 2 ^ a.length * mask b := by
  induction a with
  | nil => simp [mask]
  | cons x t ih =>
    simp only [List.cons_append, mask, ih, List.length_cons, Nat.pow_succ]
    rw [Nat.mul_add, Nat.mul_comm (2 ^ t.length) 2, Nat.mul_assoc]
    omega

theorem mask_lt (l : List Bool) : mask l < 2 ^ l.length := by
  induction l with
  | nil => simp [mask]
  | cons x t ih =>
    have := x.toNat_lt
    simp only [mask, List.length_cons, Nat.pow_succ]
    omega

/-- The lowest set bit of a mask is the first true element. -/
theorem ctz_mask (l : List Bool) (w : Nat) (hw : l.length ≤ w) (h : l.any id = true) :
    l.findIdx? id = some (ctz w (mask l)) := by
  induction l generalizing w with
  | nil => simp at h
  | cons x t ih =>
    cases w with
    | zero => simp at hw
    | succ w =>
      cases x with
      | true =>
        have : (1 + 2 * mask t) % 2 = 1 := by omega
        simp [List.findIdx?_cons, ctz, mask, this]
      | false =>
        have := ih w (by simpa using hw) (by simpa using h)
        simp [List.findIdx?_cons, ctz, mask, this, Nat.add_comm]

/-! ## One 64-byte NEON block -/

/-- A comparison lane: all ones or all zeros. -/
def lane (p : Bool) : Byte := if p then 0xFF#8 else 0#8

/-- `v.simd_lt(0x20) | v.simd_eq(b'"') | v.simd_eq(b'\\')` for one lane. -/
def hit (b : Byte) : Byte :=
  lane (b.toNat < 0x20) ||| lane (b == 0x22#8) ||| lane (b == 0x5C#8)

theorem hit_msb (b : Byte) : (hit b).msb = special b := by
  unfold hit special
  cases decide (b.toNat < 0x20) <;> cases b == 0x22#8 <;> cases b == 0x5C#8 <;> decide

/-- `u8x16::to_bitmask` on NEON: lane `i` contributes bit `i % 8` of its byte, the table
pairs lane `j` (low byte) with lane `j + 8` (high byte), and `vaddvq_u16` adds the pairs. -/
def bitmask16 (v : List Byte) : Nat :=
  let out i := (v.getD i 0).msb.toNat * 2 ^ (i % 8)
  let pair j := out j + 256 * out (j + 8)
  (pair 0 + pair 1 + pair 2 + pair 3 + pair 4 + pair 5 + pair 6 + pair 7) % 2 ^ 16

theorem bitmask16_eq (v : List Byte) (h : v.length = 16) :
    bitmask16 v = mask (v.map (·.msb)) := by
  have lt := mask_lt (v.map (·.msb))
  rw [List.length_map, h] at lt
  match v, h with
  | [a, b, c, d, e, f, g, i, j, k, l, m, n, o, p, q], _ =>
    simp only [List.map_cons, List.map_nil, mask] at lt ⊢
    simp only [bitmask16, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
      Option.getD_some, Nat.reduceAdd, Nat.reduceMod, Nat.reducePow]
    omega

/-- `u8x64::to_bitmask`: four 16-bit masks joined in lane order. -/
def bitmask64 (v : List Byte) : Nat :=
  let m k := bitmask16 ((v.drop (16 * k)).take 16)
  (m 0 ||| m 1 <<< 16) ||| (m 2 ||| m 3 <<< 16) <<< 32

theorem join {a b n : Nat} (h : a < 2 ^ n) : a ||| b <<< n = a + 2 ^ n * b := by
  rw [Nat.or_comm, Nat.shiftLeft_eq, Nat.mul_comm, ← Nat.two_pow_add_eq_or_of_lt h,
    Nat.add_comm]

theorem bitmask64_eq (v : List Byte) (h : v.length = 64) :
    bitmask64 v = mask (v.map (·.msb)) := by
  let q k := (v.drop (16 * k)).take 16
  have len : ∀ k, k < 4 → (q k).length = 16 := by
    intro k hk; simp only [q, List.length_take, List.length_drop]; omega
  have split : v = (q 0 ++ q 1) ++ (q 2 ++ q 3) := by
    have t : ∀ l : List Byte, l = l.take 16 ++ l.drop 16 := fun l => by simp
    have e : v.drop 48 = (v.drop 48).take 16 := by
      rw [List.take_of_length_le]; simp; omega
    have s0 := t v
    have s1 := t (v.drop 16)
    have s2 := t (v.drop 32)
    simp only [List.drop_drop, Nat.reduceAdd] at s1 s2
    rw [e] at s2; rw [s2] at s1; rw [s1] at s0
    simpa [q, List.append_assoc] using s0
  have lt : ∀ k, k < 4 → mask ((q k).map (·.msb)) < 2 ^ 16 := by
    intro k hk
    have := mask_lt ((q k).map (·.msb))
    rwa [List.length_map, len k hk] at this
  have l0 := lt 0 (by decide)
  have l1 := lt 1 (by decide)
  have l2 := lt 2 (by decide)
  have rhs : mask (v.map (·.msb)) =
      (mask ((q 0).map (·.msb)) + 2 ^ 16 * mask ((q 1).map (·.msb))) +
      2 ^ 32 * (mask ((q 2).map (·.msb)) + 2 ^ 16 * mask ((q 3).map (·.msb))) := by
    conv => lhs; rw [split]
    simp only [List.map_append, mask_append, List.length_append, List.length_map,
      len 0 (by decide), len 1 (by decide), len 2 (by decide)]
  rw [rhs]
  show (bitmask16 (q 0) ||| bitmask16 (q 1) <<< 16) |||
    (bitmask16 (q 2) ||| bitmask16 (q 3) <<< 16) <<< 32 = _
  rw [bitmask16_eq _ (len 0 (by decide)), bitmask16_eq _ (len 1 (by decide)),
    bitmask16_eq _ (len 2 (by decide)), bitmask16_eq _ (len 3 (by decide)),
    join l0, join l2, join (by omega)]

/-- Lane-wise OR of two vectors. -/
def orV (a b : List Byte) : List Byte := List.zipWith (· ||| ·) a b

/-- `u8x64::any`: OR the halves twice, then test the 16 remaining sign bits. -/
def any64 (v : List Byte) : Bool :=
  let h := orV (v.take 32) (v.drop 32)
  (orV (h.take 16) (h.drop 16)).any (·.msb)

theorem any_orV : ∀ {a b : List Byte}, a.length = b.length →
    (orV a b).any (·.msb) = (a.any (·.msb) || b.any (·.msb))
  | [], [], _ => rfl
  | x :: a, y :: b, h => by
    have ih := any_orV (a := a) (b := b) (by simpa using h)
    simp only [orV] at ih
    simp only [orV, List.zipWith_cons_cons, List.any_cons, ih, BitVec.msb_or]
    cases x.msb <;> cases y.msb <;> simp

theorem any64_eq (v : List Byte) (h : v.length = 64) : any64 v = v.any (·.msb) := by
  have cut : ∀ (l : List Byte) n, ((l.take n).any (·.msb) || (l.drop n).any (·.msb)) =
      l.any (·.msb) := fun l n => by
    rw [← List.any_append, List.take_append_drop]
  have hl : (orV (v.take 32) (v.drop 32)).length = 32 := by simp [orV, h]
  unfold any64
  rw [any_orV (by simp [hl]), cut, any_orV (by simp [h]), cut]

/-- Block theorem: `any` decides whether there is a match, and if there is one the lowest set
bit of the joined mask is the first. -/
theorem block_first (v : List Byte) (h : v.length = 64) :
    first v = if any64 (v.map hit) then some (ctz 64 (bitmask64 (v.map hit))) else none := by
  have hm : (v.map hit).map (·.msb) = v.map special := by simp [hit_msb]
  have ha : any64 (v.map hit) = v.any special := by
    rw [any64_eq _ (by simpa using h), List.any_map]; congr 1; funext b; exact hit_msb b
  rw [ha, bitmask64_eq _ (by simpa using h), hm]
  split
  · next hs =>
    rw [← ctz_mask _ 64 (by simp [h]) (by simpa using hs), List.findIdx?_map]; rfl
  · next hs => simpa [first] using hs

/-! ## The 8-byte SWAR scan

Subtraction can borrow into higher lanes and set false bits there, but a borrow only leaves a
lane that is itself a match, so the *lowest* set bit is exact. -/

/-- Little-endian load. -/
def word : List Byte → Nat
  | [] => 0
  | b :: t => b.toNat + 256 * word t

/-- Byte `k` repeated `n` times. -/
def rep (k : Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => k + 256 * rep k n

/-- The Rust constants are the eight-lane instances. -/
theorem constants : rep 0x01 8 = 0x0101010101010101 ∧ rep 0x80 8 = 0x8080808080808080 ∧
    rep 0x20 8 = 0x2020202020202020 ∧ rep 0x22 8 = 0x2222222222222222 ∧
    rep 0x5C 8 = 0x5C5C5C5C5C5C5C5C ∧ 256 ^ 8 = 2 ^ 64 := by decide

/-- `wrapping_sub` on `n` bytes. -/
def wsub (n a b : Nat) : Nat := (a + 256 ^ n - b) % 256 ^ n

/-- The Rust `mask` expression on `n` lanes (`n = 8` in the code). `!w` is `256^n - 1 - w`. -/
def swar (n w : Nat) : Nat :=
  (wsub n w (rep 0x20 n) ||| wsub n (w ^^^ rep 0x22 n) (rep 0x01 n) |||
    wsub n (w ^^^ rep 0x5C n) (rep 0x01 n)) &&& (256 ^ n - 1 - w) &&& rep 0x80 n

theorem word_lt (l : List Byte) : word l < 256 ^ l.length := by
  induction l with
  | nil => simp [word]
  | cons b t ih => have := b.isLt; simp only [word, List.length_cons, Nat.pow_succ]; omega

theorem rep_lt {k : Nat} (hk : k < 256) (n : Nat) : rep k n < 256 ^ n := by
  induction n with
  | zero => simp [rep]
  | succ n ih => simp only [rep, Nat.pow_succ]; omega

/-- The low lane of a subtraction. -/
theorem wsub_mod {n a k K : Nat} (hk : k < 256) (hK : K < 256 ^ n) :
    wsub (n + 1) a (k + 256 * K) % 256 = (a % 256 + 256 - k) % 256 := by
  unfold wsub
  rw [Nat.pow_succ, Nat.mod_mul_left_mod]
  omega

/-- Without a borrow from the low lane, the upper lanes subtract independently. -/
theorem wsub_div {n a k K : Nat} (hk : k ≤ a % 256) (ha : a < 256 ^ (n + 1))
    (hK : K < 256 ^ n) : wsub (n + 1) a (k + 256 * K) / 256 = wsub n (a / 256) K := by
  unfold wsub
  rw [Nat.pow_succ] at *
  generalize 256 ^ n = P at *
  by_cases h : K ≤ a / 256
  · rw [show a + P * 256 - (k + 256 * K) = (a - (k + 256 * K)) + P * 256 by omega,
      show a / 256 + P - K = (a / 256 - K) + P by omega, Nat.add_mod_right, Nat.add_mod_right,
      Nat.mod_eq_of_lt (by omega), Nat.mod_eq_of_lt (by omega)]
    omega
  · rw [Nat.mod_eq_of_lt (by omega), Nat.mod_eq_of_lt (by omega)]
    omega

/-- The mask of one lane, checked for all 256 bytes. -/
theorem lane_table : ∀ b : Fin 256,
    (((b.val + 256 - 0x20) % 256 ||| ((b.val ^^^ 0x22) + 256 - 0x01) % 256 |||
      ((b.val ^^^ 0x5C) + 256 - 0x01) % 256) &&& (255 - b.val) &&& 0x80 =
      if special (BitVec.ofFin b) then 0x80 else 0) ∧
    (special (BitVec.ofFin b) = false →
      0x20 ≤ b.val ∧ 1 ≤ b.val ^^^ 0x22 ∧ 1 ≤ b.val ^^^ 0x5C) := by
  decide +kernel

theorem swar_step (b : Byte) (t : List Byte) :
    swar (t.length + 1) (word (b :: t)) % 256 = (if special b then 0x80 else 0) ∧
    (special b = false →
      swar (t.length + 1) (word (b :: t)) / 256 = swar t.length (word t)) := by
  have hb := b.isLt
  have hw := word_lt t
  have hw' : word (b :: t) < 256 ^ (t.length + 1) := word_lt (b :: t)
  have wm : word (b :: t) % 256 = b.toNat := by simp only [word]; omega
  have wd : word (b :: t) / 256 = word t := by simp only [word]; omega
  have rm : ∀ k, k < 256 → rep k (t.length + 1) % 256 = k := by
    intro k hk; simp only [rep]; omega
  have rd : ∀ k, k < 256 → rep k (t.length + 1) / 256 = rep k t.length := by
    intro k hk; simp only [rep]; omega
  have andm : ∀ x y : Nat, (x &&& y) % 256 = x % 256 &&& y % 256 :=
    fun x y => Nat.and_mod_two_pow (n := 8)
  have orm : ∀ x y : Nat, (x ||| y) % 256 = x % 256 ||| y % 256 :=
    fun x y => Nat.or_mod_two_pow (n := 8)
  have xorm : ∀ x y : Nat, (x ^^^ y) % 256 = x % 256 ^^^ y % 256 :=
    fun x y => Nat.xor_mod_two_pow (n := 8)
  have andd : ∀ x y : Nat, (x &&& y) / 256 = x / 256 &&& y / 256 :=
    fun x y => Nat.and_div_two_pow (n := 8)
  have ord : ∀ x y : Nat, (x ||| y) / 256 = x / 256 ||| y / 256 :=
    fun x y => Nat.or_div_two_pow (n := 8)
  have xord : ∀ x y : Nat, (x ^^^ y) / 256 = x / 256 ^^^ y / 256 :=
    fun x y => Nat.xor_div_two_pow (n := 8)
  have xlt : ∀ k, k < 256 →
      word (b :: t) ^^^ rep k (t.length + 1) < 256 ^ (t.length + 1) := by
    intro k hk
    have e : 256 ^ (t.length + 1) = 2 ^ (8 * (t.length + 1)) := by rw [Nat.pow_mul]
    have r := rep_lt hk (t.length + 1)
    rw [e] at hw' r ⊢
    exact Nat.xor_lt_two_pow hw' r
  have nm : (256 ^ (t.length + 1) - 1 - word (b :: t)) % 256 = 255 - b.toNat := by
    simp only [word, Nat.pow_succ]; omega
  have nd : (256 ^ (t.length + 1) - 1 - word (b :: t)) / 256 =
      256 ^ t.length - 1 - word t := by
    simp only [word, Nat.pow_succ]; omega
  have tab := lane_table b.toFin
  have sm : ∀ a k, k < 256 → wsub (t.length + 1) a (rep k (t.length + 1)) % 256 =
      (a % 256 + 256 - k) % 256 := fun a k hk => wsub_mod hk (rep_lt hk _)
  constructor
  · unfold swar
    rw [andm, andm, orm, orm, sm _ _ (by decide), sm _ _ (by decide), sm _ _ (by decide),
      xorm, xorm, wm, nm, rm _ (by decide), rm _ (by decide), rm _ (by decide)]
    exact tab.1
  · intro hs
    obtain ⟨h1, h2, h3⟩ := tab.2 hs
    have sd : ∀ a k, k < 256 → k ≤ a % 256 → a < 256 ^ (t.length + 1) →
        wsub (t.length + 1) a (rep k (t.length + 1)) / 256 =
        wsub t.length (a / 256) (rep k t.length) :=
      fun a k hk h ha => wsub_div h ha (rep_lt hk _)
    unfold swar
    rw [andd, andd, ord, ord, nd, rd 0x80 (by decide),
      sd _ _ (by decide) (by rw [wm]; exact h1) hw',
      sd _ _ (by decide) (by rw [xorm, wm, rm _ (by decide)]; exact h2) (xlt _ (by decide)),
      sd _ _ (by decide) (by rw [xorm, wm, rm _ (by decide)]; exact h3) (xlt _ (by decide)),
      xord, xord, wd, rd _ (by decide), rd _ (by decide)]

theorem ctz_low {w m : Nat} (h : m % 256 = 0x80) : ctz (w + 8) m = 7 := by
  simp only [ctz, Nat.div_div_eq_div_mul]
  repeat rw [ite_eq_right (by omega)]
  rw [ite_eq_left (by omega)]

theorem ctz_byte {w m : Nat} (h : m % 256 = 0) : ctz (w + 8) m = 8 + ctz w (m / 256) := by
  simp only [ctz, Nat.div_div_eq_div_mul]
  repeat rw [ite_eq_right (by omega)]
  simp only [Nat.reduceMul]
  omega

/-- Word theorem: the mask is zero exactly without a match, and otherwise
`trailing_zeros() >> 3` is the first match. -/
theorem word_first (l : List Byte) :
    first l = if swar l.length (word l) ≠ 0
      then some (ctz (8 * l.length) (swar l.length (word l)) / 8) else none := by
  induction l with
  | nil => simp [first, swar, rep]
  | cons b t ih =>
    obtain ⟨lo, hi⟩ := swar_step b t
    simp only [List.length_cons, Nat.mul_add, Nat.mul_one]
    generalize swar (t.length + 1) (word (b :: t)) = m at *
    cases hs : special b with
    | true =>
      simp only [hs, ite_true] at lo
      rw [ite_eq_left (by omega), ctz_low lo]
      simp [first, List.findIdx?_cons, hs]
    | false =>
      have hi := hi hs
      simp only [hs, Bool.false_eq_true, ite_false] at lo
      have e : first (b :: t) = (first t).map (· + 1) := by
        simp [first, List.findIdx?_cons, hs]
      rw [e, ih, ctz_byte lo, hi]
      by_cases hz : swar t.length (word t) = 0
      · rw [ite_eq_right (by simp [hz]), ite_eq_right (by omega)]; rfl
      · rw [ite_eq_left hz, ite_eq_left (by omega)]
        simp only [Option.map_some, Option.some.injEq]
        omega

/-! ## The loops -/

/-- `as_chunks::<N>()` with `enumerate`: `test` handles a full chunk, `tail` the remainder.
`idx` counts the chunks already skipped. -/
def chunked (N : Nat) (test tail : List Byte → Option Nat) (idx : Nat) (l : List Byte) :
    Option Nat :=
  if _h : 0 < N ∧ N ≤ l.length then
    match test (l.take N) with
    | some k => some (idx * N + k)
    | none => chunked N test tail (idx + 1) (l.drop N)
  else (tail l).map (idx * N + ·)
termination_by l.length
decreasing_by simp only [List.length_drop]; omega

/-- If each part is a first-match scan, so is the loop: every skipped chunk was clean. -/
theorem chunked_first {N : Nat} {test tail : List Byte → Option Nat}
    (htest : ∀ c, c.length = N → test c = first c)
    (htail : ∀ l, tail l = first l) (idx : Nat) (l : List Byte) :
    chunked N test tail idx l = (first l).map (idx * N + ·) := by
  fun_induction chunked N test tail idx l with
  | case1 idx l h k hk =>
    rw [htest _ (by simp; omega)] at hk
    simp [first_prefix hk]
  | case2 idx l h hk ih =>
    rw [htest _ (by simp; omega)] at hk
    rw [ih, first_skip N h.2 hk, Option.map_map]
    congr 1; funext x
    simp only [Function.comp, Nat.add_mul, Nat.one_mul]; omega
  | case3 idx l h => rw [htail]

/-- `find_str_special_swar`. The last `< 8` bytes use the byte loop, which is `first`. -/
def scanSwar (l : List Byte) : Option Nat :=
  chunked 8 (fun c => let m := swar 8 (word c)
    if m ≠ 0 then some (ctz 64 m / 8) else none) first 0 l

/-- `find_str_special_neon`. -/
def scanNeon (l : List Byte) : Option Nat :=
  chunked 64 (fun c => let hits := c.map hit
    if any64 hits then some (ctz 64 (bitmask64 hits)) else none) scanSwar 0 l

/-- `find_str_special`: `b.get(i..)?`, then SWAR on 64 bytes, then NEON on the rest. -/
def findStrSpecial (b : List Byte) (i : Nat) : Option Nat :=
  if i ≤ b.length then
    let tail := b.drop i
    if 64 ≤ tail.length then
      match scanSwar (tail.take 64) with
      | some k => some (i + k)
      | none => (scanNeon (tail.drop 64)).map (i + 64 + ·)
    else (scanSwar tail).map (i + ·)
  else none

theorem scanSwar_first (l : List Byte) : scanSwar l = first l := by
  unfold scanSwar
  rw [chunked_first (fun c hc => by have := word_first c; rw [hc] at this; exact this.symm)
    (fun _ => rfl)]
  simp

theorem scanNeon_first (l : List Byte) : scanNeon l = first l := by
  unfold scanNeon
  rw [chunked_first (fun c hc => (block_first c hc).symm) scanSwar_first]
  simp

/-- The whole scan returns the first match at or after `i`. -/
theorem findStrSpecial_first {b : List Byte} {i : Nat} (hi : i ≤ b.length) :
    findStrSpecial b i = (first (b.drop i)).map (i + ·) := by
  unfold findStrSpecial
  simp only [hi, ite_true, scanSwar_first, scanNeon_first]
  split
  · next h =>
    split
    · next k hk => rw [first_prefix hk]; rfl
    · next hk =>
      rw [first_skip 64 h hk, Option.map_map]
      congr 1; funext x; simp only [Function.comp]; omega
  · rfl

/-- The same result by index: `j` is returned exactly when it is in bounds, special, and
nothing special lies in `[i, j)`. -/
theorem findStrSpecial_eq_some {b : List Byte} {i j : Nat} :
    findStrSpecial b i = some j ↔ i ≤ j ∧ ∃ h : j < b.length, special b[j] = true ∧
      ∀ k (hk : k < j), i ≤ k → special b[k] = false := by
  by_cases hi : i ≤ b.length
  · rw [findStrSpecial_first hi]
    simp only [first, Option.map_eq_some_iff, List.findIdx?_eq_some_iff_getElem,
      List.getElem_drop, List.length_drop]
    constructor
    · rintro ⟨x, ⟨hx, hs, hc⟩, rfl⟩
      refine ⟨by omega, by omega, hs, fun k hk hik => ?_⟩
      have := hc (k - i) (by omega)
      simpa [show i + (k - i) = k by omega] using this
    · rintro ⟨hij, hj, hs, hc⟩
      refine ⟨j - i, ⟨by omega, ?_, fun k hk => ?_⟩, by omega⟩
      · simpa [show i + (j - i) = j by omega] using hs
      · simpa using hc (i + k) (by omega) (by omega)
  · unfold findStrSpecial
    rw [ite_eq_right hi]
    simp only [reduceCtorEq, false_iff]
    rintro ⟨_, h, _⟩
    omega

/-! ## Executable sanity checks of the model -/

/-- 200 clean bytes: a miss, then a hit in the SWAR head, NEON block and tail. -/
example : let clean := List.replicate 200 0x61#8
    scanNeon clean = none ∧ findStrSpecial clean 0 = none ∧
    findStrSpecial ((clean.set 9 0x5C#8).set 8 0x22#8) 3 = some 8 ∧
    findStrSpecial ((clean.set 130 0x1F#8).set 113 0x22#8) 1 = some 113 ∧
    findStrSpecial (clean.set 199 0x5C#8) 0 = some 199 := by decide +kernel

/-! ## Matching a cached compact key -/

/-- An XOR shifted left inside a 128-bit register discards only the bytes
after the cached prefix. The low n bytes of a little-endian load are its
first n input bytes, including both the closing quote and the colon. -/
theorem compact_prefix (x y : BitVec 128) (n : Nat) (lo : 2 ≤ n) (hi : n ≤ 16) :
    ((x ^^^ y) <<< ((16 - n) * 8)) = 0#128 ↔
    x.toNat % 2 ^ (8*n) = y.toNat % 2 ^ (8*n) := by
  have width : 2 ^ 128 = 2 ^ (8*n) * 2 ^ ((16-n)*8) := by
    rw [← Nat.pow_add, show 8*n + (16-n)*8 = 128 by omega]
  rw [← BitVec.toNat_inj, BitVec.toNat_shiftLeft, BitVec.toNat_xor, BitVec.toNat_zero,
      Nat.shiftLeft_eq, width, Nat.mul_mod_mul_right, Nat.xor_mod_two_pow]
  have same (a b : Nat) : a ^^^ b = 0 ↔ a = b := by
    constructor
    · intro h
      have t := congrArg (fun z => z ^^^ b) h
      simpa [Nat.xor_assoc] using t
    · intro h; rw [h, Nat.xor_self]
  rw [Nat.mul_eq_zero, same, or_iff_left (Nat.ne_of_gt (Nat.pow_pos (by decide)))]

/-- If the cached name was checked once and the complete prefix matches,
the full scanner would stop at the very same closing quote. -/
theorem compact_first (name rest : List Byte) (ok : findStrSpecial name 0 = none) :
    findStrSpecial (name ++ (0x22#8 :: 0x3A#8 :: rest)) 0 = some name.length := by
  rw [findStrSpecial_first (Nat.zero_le _)] at ok ⊢
  simp only [List.drop_zero, Nat.zero_add, first, Option.map_eq_none_iff] at ok ⊢
  rw [List.findIdx?_append, ok, List.findIdx?_cons]
  simp [special]

/-! ## Escaped JSON length in `count_escapes_neon` -/

/-- Extra bytes beyond one raw byte in compact JSON. -/
def scalarExtra (b : Byte) : Nat :=
  if [34, 92, 8, 12, 10, 13, 9].contains b.toNat then 1
  else if b.toNat < 32 then 5 else 0

/-- The two masked contributions before the horizontal sum. -/
def laneExtra (b : Byte) : Byte :=
  let control := lane (b.toNat < 32)
  let short := lane (b == 8#8) ||| lane (b == 9#8) ||| lane (b == 10#8) |||
               lane (b == 12#8) ||| lane (b == 13#8)
  (hit b &&& 1#8) ||| (control &&& ~~~short &&& 4#8)

theorem lane_extra_table : ∀ i : Fin 256,
    (laneExtra (BitVec.ofFin i)).toNat = scalarExtra (BitVec.ofFin i) := by
  decide +kernel

theorem escape_sum_bound (l : List Byte) : (l.map scalarExtra).sum ≤ 5 * l.length := by
  induction l with
  | nil => simp
  | cons b t ih =>
    have h : scalarExtra b ≤ 5 := by unfold scalarExtra; split <;> first | decide | (split <;> decide)
    simp only [List.map_cons, List.sum_cons, List.length_cons]
    omega

/-- The wrapped byte sum in a 32-byte block equals the exact number
of additional bytes, even for a block consisting entirely of NULs. -/
theorem escape_block (l : List Byte) (h : l.length = 32) :
    (l.map (fun b => (laneExtra b).toNat)).sum % 256 = (l.map scalarExtra).sum := by
  have eq : (fun b => (laneExtra b).toNat) = scalarExtra := by
    funext b
    exact lane_extra_table b.toFin
  rw [eq, Nat.mod_eq_of_lt (by have := escape_sum_bound l; omega)]

end NeonScan

-- Expected: only Lean's standard `propext`, `Classical.choice`, `Quot.sound`.
#print axioms NeonScan.findStrSpecial_eq_some
#print axioms NeonScan.compact_prefix
#print axioms NeonScan.compact_first
#print axioms NeonScan.escape_block
