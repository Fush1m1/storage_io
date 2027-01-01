# FlashIO

iOS / macOS 向けの、フラッシュストレージにやさしいキー・バリューストアです。
小さなデータを頻繁に保存するアプリで、書き込み回数とフラッシュの摩耗を抑えながら、クラッシュや電源断にも強い保存ができます。

- 上書きせず追記だけで保存する (ログ構造化)
- 小さな書き込みをまとめて 1 回で書く
- どこまで確実に保存するかを呼び出しごとに選べる (`none` / `barrier` / `full`)
- 複数キーをアトミックに更新できる (`WriteBatch`)
- 書きかけのデータは起動時に自動で検出して捨てる

コアは Rust で書かれています。Swift・Rust・C のどれからでも使えます。

---

## 必要なもの

| 用途 | 必要なもの |
|---|---|
| Swift (iOS / macOS) | Xcode、Rust ツールチェイン (`rustup`) |
| Rust | Rust 1.80 以上 |
| C / ObjC | Rust ツールチェイン、C コンパイラ |

対応プラットフォームは iOS 14+、macOS 11+、tvOS 14+、watchOS 7+ です (Swift パッケージの宣言)。同梱のビルドスクリプトが作るのは macOS / iOS / iOS Simulator 向けのみです。Rust と C の API は Linux でも動きます。

## インストール (Swift)

Swift パッケージは、Rust コアをビルドした `build/CFlashIO.xcframework` をリンクします。このファイルはリポジトリに含まれていないため、最初に一度ビルドしてください。

```sh
git clone https://github.com/Fush1m1/storage_io.git
cd storage_io
make xcframework      # build/CFlashIO.xcframework を生成 (初回は iOS 用の Rust ターゲットを自動で追加)
```

そのあと、Xcode で **File → Add Package Dependencies… → Add Local…** からこのディレクトリを追加し、`FlashIO` をターゲットにリンクします。

> URL 指定の依存 (`.package(url: ...)`) では xcframework がビルドされないため、今のところ使えません。ローカルパッケージとして追加してください。
> Rust コアを更新したら、`make xcframework` を再実行してください。

## 使い方 (Swift)

### ストアを開く

```swift
import FlashIO

let dir = FileManager.default
    .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    .appendingPathComponent("kv")

let store = try FlashStore(directory: dir)
```

同じディレクトリを 2 か所で同時に開くと `FlashIOError.locked` になります。アプリ内では 1 つのインスタンスを共有してください (スレッドセーフです)。

### 保存・読み込み・削除

```swift
try store.put(Data("hello".utf8), forKey: "greeting")

let data: Data? = try store.value(forKey: "greeting")   // 無ければ nil

try store.removeValue(forKey: "greeting")
```

`Codable` な値はそのまま保存できます (JSON でエンコードされます)。

```swift
struct Profile: Codable { var name: String; var level: Int }

try store.set(Profile(name: "a", level: 3), forKey: "profile", durability: .barrier)
let p = try store.get(Profile.self, forKey: "profile")
```

### 保存の確実さ (Durability)

書き込み系のメソッドは `durability:` を受け取ります。省略すると `.none` です。

| 指定 | 意味 | 使いどころ |
|---|---|---|
| `.none` | メモリ上のバッファに積むだけ。最速 | キャッシュ、頻繁に変わる状態 |
| `.barrier` | 書き込み順序を保証してディスクへ。電源断で直近の分を失うことはあるが、壊れない | 普通の「保存」操作 (推奨) |
| `.full` | デバイスのキャッシュまで完全に書き出す。遅く、フラッシュも摩耗する | 購入情報など、絶対に失えないもの |

`.none` で書いた分は、バッファが満杯になったとき、`flush()` を呼んだとき、ストアを閉じたとき、アプリがバックグラウンドに移ったときにファイルへ書き出されます。

おすすめは「`.none` でどんどん書き、区切りで `flush` する」使い方です。

```swift
for item in items {
    try store.put(item.data, forKey: item.id)    // .none
}
try store.flush(.barrier)                          // まとめて 1 回だけ sync
```

### 複数キーをまとめて更新する (WriteBatch)

バッチの中身は、クラッシュしても「全部反映」か「何も反映されない」かのどちらかになります。

```swift
let batch = WriteBatch()
try batch.put(Data("1".utf8), forKey: "a")
try batch.put(Data("2".utf8), forKey: "b")
try batch.remove(forKey: "old")
try store.write(batch, durability: .barrier)
```

### 容量の回収 (コンパクション)

上書きや削除で古いデータがファイルに溜まっていきます。`compact()` で片付けてください。既定では自動で実行されますが、重い処理なので `BGProcessingTask` から実行するのがおすすめです。

```swift
var opts = FlashStoreOptions()
opts.autoCompact = false
let store = try FlashStore(directory: dir, options: opts)

// BGProcessingTask (requiresExternalPower = true) の中で
try store.compact()
```

### その他

```swift
let keys: [Data] = try store.keys()     // 全キー (順不同)
let s = try store.stats()               // keys, totalBytes, garbageRatio, writeAmplification など
store.close()                           // 明示的に閉じる (deinit でも閉じます)
```

### 単一ファイルの安全な書き込みとコピー

ストアを使わず、ファイル 1 つを安全に置き換えたいときに使えます。

```swift
try FlashFile.writeAtomically(json, to: url)             // 古い内容か新しい内容のどちらかが必ず残る
try FlashFile.clone(from: src, to: dst)                   // APFS のクローン (データをコピーしない)
```

### オプション

| プロパティ | 既定値 | 説明 |
|---|---|---|
| `segmentSize` | 8 MiB | 1 ファイルの大きさ。超えると次のファイルに切り替える |
| `writeBufferSize` | 64 KiB | まとめ書きのバッファサイズ |
| `compactionThreshold` | 0.5 | ゴミの割合がこれ以上のファイルをコンパクション対象にする |
| `autoCompact` | `true` | ファイル切り替え時に自動でコンパクションする |
| `preallocate` | `false` | 新しいファイルの領域を先に確保する |
| `closeDurability` | `.barrier` | `close()` 時の保存レベル |
| `fileProtection` | `.completeUntilFirstUserAuthentication` | データ保護クラス (iOS 系のみ) |
| `excludeFromBackup` | `false` | iCloud / iTunes バックアップから除外する |
| `flushOnBackground` | `.barrier` | バックグラウンド移行時に flush する (`nil` で無効) |

## iOS での注意点

- **メインスレッドで `.barrier` / `.full` を使わない。** ディスクへの書き出しを待つのでブロックします。
- **App Group の共有コンテナに置く場合は、バックグラウンドに移る前に `close()` する。** ファイルロックを持ったままサスペンドすると、アプリが `0xdead10cc` で強制終了されます。
- **データ保護を `.complete` にしない。** 端末ロック中のバックグラウンド処理で読めなくなります。
- 再生成できるデータなら、`excludeFromBackup = true` にするか Caches ディレクトリに置いてください。

## エラー

`FlashIOError` が投げられます。

| 値 | 意味 |
|---|---|
| `.locked` | 同じディレクトリを別の場所で開いている |
| `.invalidArgument` | 空のキー、閉じたストアへの操作など |
| `.corrupt` | ファイルの内容が壊れている |
| `.poisoned` | 以前の書き込みや sync が失敗した。ストアを開き直してください |

キーが無いことはエラーになりません (`value(forKey:)` が `nil` を返します)。

## 使い方 (Rust)

```toml
[dependencies]
flashio = { git = "https://github.com/Fush1m1/storage_io.git" }
```

```rust
use flashio::{Batch, Durability, Options, Store};

let store = Store::open("kv", Options::default())?;

store.put(b"greeting", b"hello", Durability::None)?;
let v: Option<Vec<u8>> = store.get(b"greeting")?;
store.delete(b"greeting", Durability::Barrier)?;

let mut b = Batch::new();
b.put(b"a", b"1")?;
b.delete(b"b")?;
store.write(&b, Durability::Barrier)?;   // アトミック

store.sync(Durability::Barrier)?;        // バッファを書き出す
store.compact()?;
let stats = store.stats()?;
store.close()?;                          // drop でも閉じるが、エラーを受け取るなら close
```

`Store` は `Send + Sync` なので、`Arc<Store>` で複数スレッドから使えます。

## 使い方 (C / Objective-C)

`cargo build --release` で `target/release/libflashio.a` ができます。`include/flashio.h` をインクルードしてリンクしてください。

```c
#include "flashio.h"

fio_store *s;
if (fio_store_open("kv", NULL, &s) != FIO_OK) { /* ... */ }

fio_store_put(s, "k", 1, "v", 1, FIO_DURABILITY_BARRIER);

void *val; size_t n;
if (fio_store_get(s, "k", 1, &val, &n) == FIO_OK) {
    /* ... */
    fio_free(val);                       /* 取得した値は fio_free で解放する */
}

fio_store_close(s);
```

戻り値は `FIO_OK` (0)、`FIO_E*` のエラーコード、または負の errno です。`fio_strerror()` でメッセージに変換できます。

## 開発

```sh
make test            # Rust のテスト
make test-c          # C のテストを Rust ライブラリにリンクして実行 (ASan + UBSan)
make bench           # 保存方法ごとの速度比較
make xcframework     # Swift 用の xcframework を生成
swift test           # Swift のテスト (先に make xcframework)
```
