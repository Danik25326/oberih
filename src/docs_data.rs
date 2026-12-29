#![allow(dead_code)] // довідкові дані
/// Структуровані дані для `oberih docs` — єдине джерело довідки по stdlib.
///
/// Чесне обмеження: цей список веде вручну поряд з фактичними
/// `is_core_builtin`/`stdlib_ext::is_ext`/`regex_ops::is_ext` у трьох інших
/// файлах — немає єдиного реєстру, з якого й диспетчер, і документація
/// читали б той самий список (це вимагало б рефакторингу робочих
/// диспетчерів заради документації, ризиковано для вже працюючого коду).
/// Тест нижче (`all_documented_names_are_real_builtins`) гарантує напрямок
/// "кожне задокументоване ім'я справді існує" — але НЕ гарантує зворотного
/// (що жодна нова вбудована функція не забута тут). Якщо додаєш builtin —
/// додай і сюди.
pub struct Entry {
    pub name:    &'static str,
    pub sig:     &'static str,
    pub doc:     &'static str,
    pub example: &'static str,
}

pub struct Section {
    pub title:   &'static str,
    pub entries: &'static [Entry],
}

macro_rules! e {
    ($name:expr, $sig:expr, $doc:expr, $example:expr) => {
        Entry { name: $name, sig: $sig, doc: $doc, example: $example }
    };
}

pub const SECTIONS: &[Section] = &[
    Section { title: "Ввід/вивід", entries: &[
        e!("print",      "print(...)",            "Друкує аргументи через пробіл, БЕЗ переведення рядка в кінці.", "print(\"x =\", x)"),
        e!("println",    "println(...)",          "Як `print`, але з переведенням рядка в кінці. Без аргументів — просто порожній рядок.", "println(\"готово\")"),
        e!("readLine",   "readLine() -> String",  "Читає один рядок зі стандартного вводу (без символу переведення рядка).", "let name = readLine()"),
        e!("readFile",   "readFile(path: String) -> Result<String, String>", "Читає файл цілком як текст.", "let text = readFile(\"data.txt\")?"),
        e!("writeFile",  "writeFile(path: String, content: String) -> Result<Nil, String>", "Перезаписує файл цілком.", "writeFile(\"out.txt\", \"привіт\")?"),
        e!("appendFile", "appendFile(path: String, content: String) -> Result<Nil, String>", "Дописує в кінець файлу (створює, якщо не існує).", "appendFile(\"log.txt\", \"рядок\\n\")?"),
    ]},
    Section { title: "HTTP", entries: &[
        e!("httpGet",    "httpGet(url: String) -> Result<Map, String>",                 "GET-запит (http:// або https://). Повертає Map з полями `status` і `body`. НЕ блокує планувальник: задача призупиняється, решта `spawn`-задач працює, поки чекає мережа.", "let r = httpGet(\"https://example.com\")?"),
        e!("httpPost",   "httpPost(url: String, body: String) -> Result<Map, String>",   "POST-запит з тілом.", "httpPost(url, jsonStringify(data))?"),
        e!("httpPut",    "httpPut(url: String, body: String) -> Result<Map, String>",    "PUT-запит з тілом.", "httpPut(url, body)?"),
        e!("httpRequest", "httpRequest(method: String, url: String, options: Map) -> Result<Map, String>", "HTTP-запит із власними заголовками. options: `headers` (Map), `body` (String), `timeout` (с, за замовчуванням 10). Метод: GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS. Відповідь: status, body, ok, headers (ключі з малих літер). CR/LF у методі, шляху чи заголовках, а також заголовки Host/Content-Length/Connection/Transfer-Encoding відхиляються; невідомий параметр options — помилка.", "httpRequest(\"POST\", url, {\"headers\": {\"Authorization\": \"Bearer \" + token, \"Content-Type\": \"application/json\"}, \"body\": jsonStringify(data)})"),
        e!("httpDelete", "httpDelete(url: String) -> Result<Map, String>",               "DELETE-запит.", "httpDelete(url)?"),
    ]},
    Section { title: "Логи й метрики", entries: &[
        e!("logInfo",  "logInfo(message: String[, fields: Map]) -> Nil", "Записує структурований лог рівня info: один рядок на подію. Формат — JSON (коли stdout не термінал, наприклад у контейнері) або читабельний текст (у терміналі); `OBERIH_LOG_FORMAT=json|text` перевизначає. Поля з `fields` додаються до запису. Значення з переводом рядка екрануються (захист від підробки логу). Імена `ts`, `level`, `msg` зарезервовано: такі поля отримають префікс `field_`.", "logInfo(\"замовлення створено\", {\"id\": 42, \"user\": \"ann\"})"),
        e!("logWarn",  "logWarn(message: String[, fields: Map]) -> Nil", "Лог рівня warn.", "logWarn(\"повільна відповідь\", {\"ms\": 950})"),
        e!("logError", "logError(message: String[, fields: Map]) -> Nil", "Лог рівня error.", "logError(\"оплата не пройшла\", {\"code\": 502})"),
        e!("logDebug", "logDebug(message: String[, fields: Map]) -> Nil", "Лог рівня debug; за замовчуванням приховано, вмикається `OBERIH_LOG_LEVEL=debug`.", "logDebug(\"кеш промах\", {\"key\": \"u:1\"})"),
        e!("log",      "log(level: String, message: String[, fields: Map]) -> Nil", "Те саме, що logInfo/..., але рівень задається рядком: debug, info, warn, error. Мінімальний рівень — `OBERIH_LOG_LEVEL` (за замовчуванням info).", "log(\"warn\", \"квота вичерпується\")"),
        e!("metricInc", "metricInc(name: String) -> Nil", "Збільшує користувацький лічильник на 1 (створює його, якщо ще немає). Ім'я: літери, цифри, `_` і `:`, не з цифри; префікс `oberih_` зарезервовано; до 1000 різних лічильників.", "metricInc(\"orders_created\")"),
        e!("metricAdd", "metricAdd(name: String, value: Number) -> Nil", "Збільшує користувацький лічильник на невід'ємне скінченне число.", "metricAdd(\"bytes_sent\", 512)"),
        e!("metrics",   "metrics() -> String", "Метрики процесу у текстовому форматі Prometheus: вбудовані (`oberih_http_requests_total{method,status}`, гістограма `oberih_http_request_duration_seconds`, `oberih_http_in_flight_requests`, `oberih_http_rejected_total`, `oberih_uptime_seconds`) і користувацькі. Віддайте з будь-якого маршруту: `Response(200, metrics(), {\"Content-Type\": \"text/plain; version=0.0.4\"})`. Шлях у мітки не потрапляє (щоб довільні URL не роздули реєстр).", "metrics()"),
    ]},
    Section { title: "Паралелізм", entries: &[
        e!("parallelMap", "parallelMap(f: Fn, items: List[, workers: Number]) -> List<Result>", "Виконує `f(елемент)` для кожного елемента на ІНШИХ ЯДРАХ: кожен потік має власну VM, а значення передаються глибокою копією (спільного стану немає, гонок немає). Повертає список `Ok(значення)`/`Err(повідомлення)` у порядку вхідного списку; помилка одного елемента не зачіпає решту. workers: 1..=64, за замовчуванням — кількість ядер. Передати можна числа, рядки, списки, Map, структури, Ok/Err, функції, замикання (захоплені значення копіюються). Не можна: дескриптори spawn, WeakRef, цикли посилань. Зміни, які `f` робить у списках чи структурах, викликач НЕ бачить — результат лише значенням. Задача призупиняється, решта `spawn`-задач і HTTP-сервер працюють далі.", "let r = parallelMap(heavy, [1, 2, 3, 4])"),
        e!("spawnParallel", "spawnParallel(f: Fn, арг...) -> SpawnHandle", "Запускає `f(арг...)` на ІНШОМУ ЯДРІ (як goroutine) і повертає хендл: `h.join()`, `h.join(таймаут)`, `h.isDone()`. Дані СПІЛЬНІ, без копіювання: список/Map/struct, передані в `f`, — ті самі об'єкти, що й у викликача (окремі операції над ними атомарні; складені — захищайте `mutexLock`, каналами чи `atomicAdd`). Хендл можна `join`-ити лише на ядрі, що його створило. Увага: збирач циклів (`gcCollectCycles`) після першого `spawnParallel` вимкнено.", "let h = spawnParallel(heavy, data, 40)\nlet r = h.join()"),
        e!("channel", "channel(місткість: Number = 0) -> Channel", "Канал у стилі Go між задачами й ядрами. Місткість 0 — безбуферний (відправник чекає отримувача). `chanSend(ch, v)`, `chanRecv(ch)` призупиняють ЗАДАЧУ, а не потік ОС.", "let ch = channel(8)"),
        e!("chanSend", "chanSend(ch: Channel, v) -> Result", "Надсилає значення; якщо канал повний — призупиняє задачу. `Ok(nil)` або `Err(\"канал закрито\")`.", "chanSend(ch, 42)"),
        e!("chanRecv", "chanRecv(ch: Channel) -> Result", "Отримує значення; якщо порожньо — призупиняє задачу. `Ok(значення)` або `Err(\"канал закрито\")`, коли канал закрито й спорожнів.", "match chanRecv(ch) { Ok(v) => ..., Err(e) => ... }"),
        e!("chanTryRecv", "chanTryRecv(ch: Channel) -> Result", "Без блокування: `Ok(значення)`, `Err(\"порожньо\")` або `Err(\"канал закрито\")`.", "chanTryRecv(ch)"),
        e!("chanClose", "chanClose(ch: Channel) -> Result", "Закриває канал: отримувачі дочитують буфер, далі бачать `Err(\"канал закрито\")`; відправники отримують помилку.", "chanClose(ch)"),
        e!("chanLen", "chanLen(ch: Channel) -> Number", "Скільки значень зараз у буфері каналу.", "chanLen(ch)"),
        e!("mutexNew", "mutexNew() -> Channel", "Створює м'ютекс (канал місткості 1 з одним жетоном). Захищає складені операції над спільними даними.", "let m = mutexNew()"),
        e!("mutexLock", "mutexLock(m: Channel) -> Result", "Захоплює м'ютекс; якщо зайнятий — призупиняє задачу (не потік).", "mutexLock(m)"),
        e!("mutexUnlock", "mutexUnlock(m: Channel) -> Result", "Відпускає м'ютекс. `Err`, якщо він не був заблокований.", "mutexUnlock(m)"),
        e!("atomicAdd", "atomicAdd(xs: List, i: Number, d: Number) -> Number", "Атомарно додає `d` до `xs[i]` (під замком списку) і повертає нове значення — без гонок між ядрами.", "atomicAdd(counter, 0, 1)"),
        e!("atomicCas", "atomicCas(xs: List, i: Number, очікуване, нове) -> Bool", "Атомарно: якщо `xs[i] == очікуване`, записує `нове` й повертає `true`.", "atomicCas(flag, 0, 0, 1)"),
    ]},
    Section { title: "HTTP-сервер", entries: &[
        e!("serve",      "serve(port: Number, handler: Fn[, host: String[, options: Map]]) -> Result<Nil, String>", "Запускає HTTP-сервер і працює, доки не буде викликано `stopServer()`. Кожен запит виконується в окремій кооперативній задачі: обробник може `sleep`, `httpGet` тощо, не блокуючи інші запити. Обробник отримує struct `Request` з полями `method`, `path`, `query` (Map), `headers` (Map, імена малими літерами), `body`, `remote`. Він повертає: `String` (200), Map/struct з полями `status` (за замовчуванням 200), `body`, `headers`, або `nil` (204). Помилка в обробнику -> 500 (деталі лише в stderr). За замовчуванням слухає 0.0.0.0. Четвертий аргумент — налаштування: `rateLimit` (запитів/с на клієнта; понад ліміт — 429 з Retry-After), `burst`, `trustForwarded` (брати клієнта з останнього X-Forwarded-For за проксі), `health` (вбудовані `/healthz` і `/readyz`; `/readyz` віддає 503 під час graceful shutdown — для Kubernetes/балансувальників), `metrics` (вбудований `/metrics` у форматі Prometheus). Підтримується keep-alive; обмеження: тіло — лише текст, до 1 МБ, до 512 одночасних з'єднань.", "serve(8080, handle, \"0.0.0.0\", {\"rateLimit\": 20})"),
        e!("stopServer", "stopServer() -> Nil", "Припиняє приймати нові з'єднання; `serve` повернеться, коли завершаться всі запити, що вже обробляються. Викликається з обробника або іншої задачі.", "stopServer()"),
    ]},
    Section { title: "JSON (об'єкти ↔ Map)", entries: &[
        e!("jsonParse",     "jsonParse(s: String) -> Result<Value, String>", "Розбирає JSON. Об'єкти стають `Map`, масиви — `List`.", "let cfg = jsonParse(text)?"),
        e!("jsonStringify", "jsonStringify(v: Value) -> String",             "Серіалізує в компактний однорядковий JSON.", "jsonStringify({\"a\": 1})"),
        e!("jsonPretty",    "jsonPretty(v: Value) -> String",                "Як `jsonStringify`, але з відступами для читабельності.", "jsonPretty(cfg)"),
    ]},
    Section { title: "Конвертація типів", entries: &[
        e!("toString", "toString(v: Value) -> String", "Будь-яке значення в рядок (те саме представлення, що й `print`).", "toString(42)"),
        e!("toNumber", "toNumber(s: String) -> Number", "Рядок у число; падає з помилкою виконання, якщо рядок не число (див. `parseNumber` для безпечної версії).", "toNumber(\"3.14\")"),
        e!("toBool",   "toBool(v: Value) -> Bool",      "Приведення до Bool (0, \"\", Nil — хибні; інше — true).", "toBool(x)"),
    ]},
    Section { title: "Рядки", entries: &[
        e!("strLen",        "strLen(s: String) -> Number",                     "Довжина в СИМВОЛАХ (не байтах) — коректно для кирилиці/емодзі.", "strLen(\"привіт\")"),
        e!("strTrim",       "strTrim(s: String) -> String",                    "Прибирає пробіли з обох країв.", "strTrim(\"  x  \")"),
        e!("strUpper",      "strUpper(s: String) -> String",                   "У верхній регістр.", "strUpper(\"abc\")"),
        e!("strLower",      "strLower(s: String) -> String",                   "У нижній регістр.", "strLower(\"ABC\")"),
        e!("strContains",   "strContains(s: String, sub: String) -> Bool",     "Чи містить підрядок.", "strContains(\"hello\", \"ell\")"),
        e!("strStartsWith", "strStartsWith(s: String, p: String) -> Bool",     "Чи починається з префікса.", "strStartsWith(\"hello\", \"he\")"),
        e!("strEndsWith",   "strEndsWith(s: String, p: String) -> Bool",       "Чи закінчується суфіксом.", "strEndsWith(\"hello\", \"lo\")"),
        e!("strSplit",      "strSplit(s: String, sep: String) -> List<String>","Розбиває за роздільником.", "strSplit(\"a,b,c\", \",\")"),
        e!("strJoin",       "strJoin(sep: String, xs: List<String>) -> String","З'єднує список рядків через роздільник (приймає і зворотний порядок аргументів).", "strJoin(\"-\", [\"a\", \"b\"])"),
        e!("strReplace",    "strReplace(s: String, from: String, to: String) -> String", "Замінює ВСІ входження підрядка.", "strReplace(\"aXb\", \"X\", \"_\")"),
        e!("strSlice",      "strSlice(s: String, from: Number, to: Number) -> String",   "Підрядок [from, to) за символами.", "strSlice(\"hello\", 1, 3)"),
        e!("strIndexOf",    "strIndexOf(s: String, sub: String) -> Number",    "Індекс (у символах) першого входження, або -1.", "strIndexOf(\"hello\", \"l\")"),
        e!("strRepeat",     "strRepeat(s: String, n: Number) -> String",       "Повторює рядок n разів.", "strRepeat(\"ab\", 3)"),
        e!("strPadLeft",    "strPadLeft(s: String, width: Number, fill: String?) -> String",  "Доповнює ЗЛІВА до ширини (символ-заповнювач типово — пробіл).", "strPadLeft(\"7\", 3, \"0\")"),
        e!("strPadRight",   "strPadRight(s: String, width: Number, fill: String?) -> String", "Доповнює СПРАВА до ширини.", "strPadRight(\"ab\", 5, \".\")"),
    ]},
    Section { title: "Числа", entries: &[
        e!("floor", "floor(x: Number) -> Number", "Округлення вниз.", "floor(2.7)"),
        e!("ceil",  "ceil(x: Number) -> Number",  "Округлення вгору.", "ceil(2.1)"),
        e!("round", "round(x: Number) -> Number", "Округлення до найближчого цілого.", "round(2.5)"),
        e!("abs",   "abs(x: Number) -> Number",   "Модуль числа.", "abs(0 - 3)"),
        e!("sqrt",  "sqrt(x: Number) -> Number",  "Квадратний корінь.", "sqrt(16)"),
        e!("pow",   "pow(base: Number, exp: Number) -> Number", "Піднесення до степеня.", "pow(2, 10)"),
        e!("min",   "min(a: Number, b: Number) -> Number", "Менше з двох.", "min(3, 1)"),
        e!("max",   "max(a: Number, b: Number) -> Number", "Більше з двох.", "max(3, 1)"),
        e!("sin",   "sin(x: Number) -> Number", "Синус (радіани).", "sin(pi() / 2)"),
        e!("cos",   "cos(x: Number) -> Number", "Косинус (радіани).", "cos(0)"),
        e!("tan",   "tan(x: Number) -> Number", "Тангенс (радіани).", "tan(0)"),
        e!("log",   "log(x: Number, base: Number?) -> Number", "Натуральний логарифм, або за довільною основою з другим аргументом.", "log(1024, 2)"),
        e!("exp",   "exp(x: Number) -> Number", "e в степені x.", "exp(1)"),
        e!("pi",    "pi() -> Number", "Число π.", "pi()"),
        e!("sign",  "sign(x: Number) -> Number", "-1, 0 або 1 залежно від знаку.", "sign(0 - 5)"),
        e!("random",     "random() -> Number", "Псевдовипадкове з [0, 1).", "random()"),
        e!("randInt",    "randInt(lo: Number, hi: Number) -> Number", "Псевдовипадкове ціле з [lo, hi] (межі включно).", "randInt(1, 6)"),
        e!("seedRandom", "seedRandom(n: Number) -> Nil", "Фіксує послідовність `random`/`randInt` (для тестів).", "seedRandom(42)"),
        e!("parseNumber","parseNumber(s: String) -> Result<Number, String>", "Безпечний `toNumber` — повертає Err замість падіння на нечисловому рядку.", "parseNumber(\"abc\")"),
    ]},
    Section { title: "Map", entries: &[
        e!("keys",      "keys(m: Map) -> List",            "Ключі в порядку вставки. Так само: `m.keys()`.", "keys({\"a\": 1})"),
        e!("values",    "values(m: Map) -> List",           "Значення в порядку вставки.", "values(m)"),
        e!("entries",   "entries(m: Map) -> List<List>",    "Пари [ключ, значення].", "entries(m)"),
        e!("mapHas",    "mapHas(m: Map, k) -> Bool",        "Чи є ключ. Так само: `m.has(k)`.", "mapHas(m, \"a\")"),
        e!("mapGet",    "mapGet(m: Map, k, default?) -> Value", "Значення або `default` (типово Nil), якщо ключа немає.", "mapGet(m, \"x\", 0)"),
        e!("mapSet",    "mapSet(m: Map, k, v) -> Map",      "Встановлює значення НА МІСЦІ, повертає той самий Map.", "mapSet(m, \"a\", 1)"),
        e!("mapDelete", "mapDelete(m: Map, k) -> Value",    "Видаляє ключ, повертає видалене значення (або Nil).", "mapDelete(m, \"a\")"),
        e!("mapMerge",  "mapMerge(a: Map, b: Map) -> Map",  "НОВИЙ Map: вміст `a` + `b` (при збігу ключів виграє `b`).", "mapMerge(defaults, overrides)"),
    ]},
    Section { title: "Списки", entries: &[
        e!("len",      "len(x: List|Map|String) -> Number", "Довжина/кількість елементів.", "len([1, 2, 3])"),
        e!("push",     "push(xs: List, v) -> List",    "НОВИЙ список з доданим елементом (xs не змінюється).", "push([1, 2], 3)"),
        e!("append",   "append(xs: List, v) -> List",  "Додає елемент НА МІСЦІ (O(1)), повертає той самий список.", "append(xs, 3)"),
        e!("pop",      "pop(xs: List) -> List",        "Новий список без останнього елемента.", "pop([1, 2, 3])"),
        e!("first",    "first(xs: List) -> Value",     "Перший елемент.", "first([1, 2])"),
        e!("last",     "last(xs: List) -> Value",      "Останній елемент.", "last([1, 2])"),
        e!("reverse",  "reverse(xs: List) -> List",    "Новий список у зворотному порядку.", "reverse([1, 2, 3])"),
        e!("contains", "contains(xs: List, v) -> Bool","Чи є елемент у списку.", "contains([1, 2], 2)"),
        e!("indexOf",  "indexOf(xs: List, v) -> Number","Індекс першого входження або -1.", "indexOf(xs, 4)"),
        e!("range",    "range(from: Number, to: Number) -> List<Number>", "Список [from, to).", "range(0, 5)"),
        e!("slice",    "slice(xs: List, from: Number, to: Number?) -> List", "Підсписок [from, to) (to типово — до кінця).", "slice(xs, 1, 3)"),
        e!("concat",   "concat(a: List, b: List) -> List", "Новий список — об'єднання двох.", "concat([1], [2])"),
        e!("sort",     "sort(xs: List) -> List",       "Новий відсортований список (Number, String або Bool).", "sort([3, 1, 2])"),
        e!("sum",      "sum(xs: List<Number>) -> Number","Сума елементів.", "sum([1, 2, 3.5])"),
    ]},
    Section { title: "Функції вищого порядку (приймають ім'я функції або лямбду)", entries: &[
        e!("map",    "map(xs: List, f: Fn) -> List",        "Новий список: f(x) для кожного x.", "map(xs, fn(x) => x * 2)"),
        e!("filter", "filter(xs: List, f: Fn) -> List",      "Новий список з елементів, де f(x) істинне.", "filter(xs, isEven)"),
        e!("reduce", "reduce(xs: List, f: Fn, init?) -> Value", "Згортає список: f(acc, x). Без init бере перший елемент.", "reduce(xs, add, 0)"),
        e!("each",   "each(xs: List, f: Fn) -> Nil",          "Викликає f(x) для кожного елемента (заради побічного ефекту).", "each(xs, println)"),
        e!("any",    "any(xs: List, f: Fn) -> Bool",          "Чи істинне f(x) хоч для одного елемента.", "any(xs, isNegative)"),
        e!("all",    "all(xs: List, f: Fn) -> Bool",          "Чи істинне f(x) для всіх елементів.", "all(xs, isPositive)"),
        e!("find",   "find(xs: List, f: Fn) -> Value",        "Перший елемент, де f(x) істинне, або Nil.", "find(xs, isEven)"),
        e!("sortBy", "sortBy(xs: List, keyFn: Fn) -> List",   "Стабільне сортування за ключем keyFn(x).", "sortBy(people, fn(p) => p.age)"),
    ]},
    Section { title: "Час", entries: &[
        e!("now",           "now() -> Number",      "Поточний час, мс від 1970-01-01 UTC.", "let t = now()"),
        e!("chargeBudget", "chargeBudget(tokens: Number[, cost: Number]) -> Nil", "Списує витрату з усіх активних `budget`-ів (поточної функції та зовнішніх). Якщо хоч одного не вистачає — нічого не списується й піднімається помилка `budget exceeded: tokens|cost` (як `?`: спрацює fallback, повтори не запускаються). Поза `budget` нічого не робить.", "chargeBudget(1200, 0.02)"),
        e!("budgetLeft", "budgetLeft() -> Map | Nil", "Скільки лишилось у найсуворішому з активних бюджетів: `{\"tokens\": N|nil, \"cost\": N|nil}`; поза `budget` — `nil`.", "let left = budgetLeft()"),
        e!("currentIdempotencyKey", "currentIdempotencyKey() -> Any", "Ключ найближчого активного `idempotent`-виклику (значення виразу з `idempotent(key: …)`); поза ним — `nil`.", "currentIdempotencyKey()"),
        e!("sleep",         "sleep(ms: Number) -> Nil", "Призупиняє ПОТОЧНУ задачу на вказану кількість мілісекунд; інші задачі (`spawn`) тим часом виконуються (не блокує планувальник).", "sleep(1000)"),
        e!("isoTime",       "isoTime(ms: Number, offsetMin: Number?) -> String", "ISO 8601 рядок; необов'язковий зсув від UTC у хвилинах.", "isoTime(now(), 180)"),
        e!("dateParts",     "dateParts(ms: Number, offsetMin: Number?) -> Map", "{year, month, day, hour, minute, second, millisecond, weekday(1=Пн)}.", "dateParts(now()).year"),
        e!("timeFromParts", "timeFromParts(y, mo, d, h?, mi?, s?, offsetMin?) -> Number", "Складові дати/часу -> мс від епохи.", "timeFromParts(2026, 9, 28)"),
        e!("parseIso",      "parseIso(s: String) -> Result<Number, String>", "Розбирає ISO 8601 рядок у мс від епохи.", "parseIso(\"2026-09-28T12:00:00Z\")?"),
    ]},
    Section { title: "Файли (додатково)", entries: &[
        e!("fileExists", "fileExists(path: String) -> Bool",            "Чи існує файл/директорія за шляхом.", "fileExists(\"cfg.toml\")"),
        e!("readLines",  "readLines(path: String) -> Result<List<String>, String>", "Файл як список рядків (без завершального порожнього).", "readLines(\"log.txt\")?"),
        e!("listDir",    "listDir(path: String) -> Result<List<String>, String>",   "Імена файлів у директорії, відсортовані.", "listDir(\".\")?"),
        e!("deleteFile", "deleteFile(path: String) -> Result<Nil, String>",         "Видаляє файл.", "deleteFile(\"tmp.txt\")?"),
        e!("mkdir",      "mkdir(path: String) -> Result<Nil, String>",              "Створює директорію (і проміжні теки).", "mkdir(\"out/sub\")?"),
    ]},
    Section { title: "Регулярні вирази", entries: &[
        e!("regex",         "regex(pattern: String) -> Result<Regex, String>", "Компілює шаблон один раз — ефективно для повторного використання.", "let re = regex(\"\\\\d+\")?"),
        e!("reTest",        "reTest(pattern: String, s: String) -> Bool",      "Чи є збіг. Компілює шаблон щоразу — для одноразового використання.", "reTest(\"(?i)hello\", s)"),
        e!("reFind",        "reFind(pattern: String, s: String) -> Map|Nil",   "Перший збіг: {text, start, end, groups} або Nil.", "reFind(\"\\\\d+\", s)"),
        e!("reFindAll",     "reFindAll(pattern: String, s: String) -> List<Map>", "Усі неперекриваючі збіги.", "reFindAll(\"\\\\w+\", s)"),
        e!("reReplace",     "reReplace(pattern: String, s: String, repl: String) -> String", "Замінює ПЕРШИЙ збіг. `$1`, `$2` — посилання на групи.", "reReplace(\"(\\\\d+)\", s, \"[$1]\")"),
        e!("reReplaceAll",  "reReplaceAll(pattern: String, s: String, repl: String) -> String", "Замінює ВСІ збіги.", "reReplaceAll(\"\\\\d\", s, \"*\")"),
        e!("reSplit",       "reSplit(pattern: String, s: String) -> List<String>", "Розбиває рядок за шаблоном-роздільником.", "reSplit(\"\\\\s*,\\\\s*\", s)"),
    ]},
    Section { title: "Методи Regex (на значенні, отриманому від regex(...))", entries: &[
        e!("Regex.test",       "r.test(s: String) -> Bool",           "Чи є збіг.", "r.test(s)"),
        e!("Regex.find",       "r.find(s: String) -> Map|Nil",        "Перший збіг.", "r.find(s)"),
        e!("Regex.findAll",    "r.findAll(s: String) -> List<Map>",   "Усі збіги.", "r.findAll(s)"),
        e!("Regex.replace",    "r.replace(s, repl: String) -> String","Заміна першого збігу.", "r.replace(s, \"$1\")"),
        e!("Regex.replaceAll", "r.replaceAll(s, repl: String) -> String", "Заміна всіх збігів.", "r.replaceAll(s, \"*\")"),
        e!("Regex.split",      "r.split(s: String) -> List<String>",  "Розбиття за шаблоном.", "r.split(s)"),
        e!("Regex.source",     "r.source() -> String",                "Вихідний текст шаблону.", "r.source()"),
    ]},
    Section { title: "Типи та інтроспекція", entries: &[
        e!("typeOf", "typeOf(v: Value) -> String", "Назва типу значення: Number/String/Bool/Nil/List/Map/Result/Fn/Regex, або ім'я struct/enum.", "typeOf(42)"),
    ]},
    Section { title: "Процес", entries: &[
        e!("exit", "exit(code: Number) -> Nil", "Завершує процес з кодом виходу.", "exit(1)"),
        e!("args", "args() -> List<String>",    "Аргументи командного рядка.", "args()"),
        e!("env",  "env(name: String) -> Result<String, String>", "Змінна середовища.", "env(\"HOME\")?"),
    ]},
    Section { title: "Хеші, підписи, кодування", entries: &[
        e!("sha256",          "sha256(s: String) -> String",                 "SHA-256 від UTF-8 байтів рядка, hex нижнім регістром (64 символи).", "sha256(\"abc\")"),
        e!("hmacSha256",      "hmacSha256(key: String, msg: String) -> String", "HMAC-SHA256 (RFC 2104), hex. Ключ — звичайний рядок UTF-8.", "hmacSha256(secret, payload)"),
        e!("hmacSha256Hex",   "hmacSha256Hex(keyHex: String, msg: String) -> Result<String, String>", "HMAC-SHA256 із ключем у hex: для ланцюжків (AWS SigV4), де ключ — сирі байти попереднього HMAC. Err, якщо ключ не hex.", "let k2 = hmacSha256Hex(k1, \"eu-west-1\")?"),
        e!("constantTimeEq",  "constantTimeEq(a: String, b: String) -> Bool", "Порівняння за сталий час. Підписи вебхуків і токени порівнюйте ТІЛЬКИ так, а не через `==` (інакше час відповіді видає, скільки символів збіглось).", "constantTimeEq(expected, received)"),
        e!("hexEncode",       "hexEncode(s: String) -> String",              "Рядок -> hex (по два символи на байт UTF-8).", "hexEncode(\"AB\")"),
        e!("hexDecode",       "hexDecode(hex: String) -> Result<String, String>", "hex -> рядок. Err, якщо hex некоректний або байти не є UTF-8.", "hexDecode(\"4142\")?"),
        e!("base64Encode",    "base64Encode(s: String) -> String",           "Base64 за RFC 4648 (з `=`).", "base64Encode(\"foobar\")"),
        e!("base64Decode",    "base64Decode(s: String) -> Result<String, String>", "Зворотне до `base64Encode`. Err, якщо вхід некоректний або результат не UTF-8.", "base64Decode(s)?"),
        e!("base64UrlEncode", "base64UrlEncode(s: String) -> String",        "Base64url (`-` і `_`, без `=`): для JWT.", "base64UrlEncode(header)"),
        e!("base64UrlDecode", "base64UrlDecode(s: String) -> Result<String, String>", "Зворотне до `base64UrlEncode`.", "base64UrlDecode(part)?"),
        e!("base64EncodeHex",    "base64EncodeHex(hex: String) -> Result<String, String>",    "hex сирих байтів -> Base64. Для підписів: перетворення результату `hmacSha256` у формат токена.", "base64EncodeHex(hmacSha256(key, msg))?"),
        e!("base64UrlEncodeHex", "base64UrlEncodeHex(hex: String) -> Result<String, String>", "hex сирих байтів -> Base64url без `=`: підпис JWT HS256 = `base64UrlEncodeHex(hmacSha256(secret, header + \".\" + payload))`.", "let sig = base64UrlEncodeHex(hmacSha256(secret, input))?"),
        e!("base64DecodeToHex",   "base64DecodeToHex(s: String) -> Result<String, String>",    "Base64 -> hex сирих байтів (зворотне до `base64EncodeHex`).", "base64DecodeToHex(sig)?"),
        e!("base64UrlDecodeToHex","base64UrlDecodeToHex(s: String) -> Result<String, String>", "Base64url -> hex: підпис із токена для порівняння через `constantTimeEq`.", "constantTimeEq(base64UrlDecodeToHex(part)?, hmacSha256(secret, input))"),
        e!("uuid",            "uuid() -> String",                            "Випадковий UUID v4 з криптографічного генератора ОС.", "let id = uuid()"),
        e!("randomHex",       "randomHex(bytes: Number) -> String",          "Криптографічно випадкові байти (1..=1024) у hex: для токенів і ключів сесій.", "let token = randomHex(32)"),
    ]},
    Section { title: "Відладка", entries: &[
        e!("debug",   "debug(...) -> Nil",          "Друкує аргументи з типами в stderr (напр. 5 (Number)).", "debug(x, y)"),
        e!("assertEq", "assertEq(actual, expected, msg: String?) -> Nil", "Помилка, якщо значення різні; у повідомленні — очікуване й отримане. Для `oberih test`.", "assertEq(add(1, 2), 3)"),
        e!("assertNe", "assertNe(a, b, msg: String?) -> Nil", "Помилка, якщо значення однакові.", "assertNe(id1, id2)"),
        e!("assert",  "assert(cond: Bool, msg: String?) -> Nil", "Помилка виконання, якщо `cond` хибне.", "assert(x > 0, \"x має бути додатним\")"),
        e!("panic",   "panic(msg: String) -> Nil",  "Негайно завершує з помилкою виконання.", "panic(\"недосяжний код\")"),
        e!("gcstats", "gcstats() -> Nil",           "Друкує статистику GC в stdout. Для програмного доступу використовуйте gcStats().", "gcstats()"),
    ]},
    Section { title: "Збирач циклів", entries: &[
        e!("gcStats",         "gcStats() -> Map",                  "Статистика GC як Map: {allocs, drops, live}.", "let s = gcStats()"),
        e!("gcCollectCycles", "gcCollectCycles(...roots) -> Number", "Розриває цикли (struct/List/Map), недосяжні з переданих roots. Повертає кількість очищених об'єктів. У REPL запускається автоматично.", "gcCollectCycles(stillNeeded)"),
    ]},
    Section { title: "WeakRef", entries: &[
        e!("weakRef", "weakRef(v: Struct) -> WeakRef", "Слабке посилання — не заважає звичайному refcounting звільнити об'єкт.", "let w = weakRef(node)"),
        e!("upgrade", "upgrade(w: WeakRef) -> Result<Struct, String>", "Сильне посилання, якщо об'єкт ще живий, інакше Err.", "upgrade(w)?"),
        e!("isAlive", "isAlive(w: WeakRef) -> Bool", "Чи живий ще об'єкт, на який вказує слабке посилання.", "isAlive(w)"),
    ]},
    Section { title: "Модифікатори стійкості (у сигнатурі resilient fn)", entries: &[
        e!("deadline",          "deadline(N(ms|s|m))",               "Максимальний час виконання. Обов'язковий для resilient fn — компіляція падає без нього.", "deadline(500ms)"),
        e!("retryBudget",       "retryBudget(n: Number)",            "Скільки разів повторити виклик при помилці.", "retryBudget(3)"),
        e!("fallback",          "fallback(value)",                   "Значення, яке повернути, якщо всі спроби вичерпано.", "fallback(\"n/a\")"),
        e!("circuitBreaker",    "circuitBreaker(threshold: Number)", "Кількість підряд помилок, після якої виклики одразу відхиляються без спроб.", "circuitBreaker(5)"),
        e!("rateLimit",         "rateLimit(n: Number, per: N(ms|s|m))", "Не більше n викликів за період.", "rateLimit(10, per: 1s)"),
        e!("idempotent",        "idempotent(key: Expr)",             "Ключ ідемпотентності: виклик із ключем, що вже УСПІШНО завершився, не виконується знову — повертається збережений результат (у межах процесу, до 10 000 ключів). Ключ — вираз над параметрами; усередині функції його віддає `currentIdempotencyKey()` (корисно для заголовка `Idempotency-Key`). Обов'язковий для `hedging`.", "idempotent(key: orderId)"),
        e!("cache",             "cache(ttl: N(ms|s|m))",             "Запам'ятовує УСПІШНИЙ результат за значеннями аргументів на ttl; помилки не кешуються, кожен виклик отримує незалежну копію (зміна повернутого списку не псує кеш). До 10 000 записів у процесі.", "cache(ttl: 5m)"),
        e!("hedging",           "hedging(after: N(ms|s|m))",         "Якщо спроба не завершилась за вказаний час, паралельно стартує друга; виграє перша УСПІШНА, програвша скасовується. Потребує `idempotent` (побічні ефекти можуть виконатись двічі). Паралельність кооперативна: працює, поки перша чекає мережу чи `sleep`.", "hedging(after: 200ms)"),
        e!("durable",           "durable",                           "Результат успішного виклику записується на диск (`OBERIH_DURABLE_DIR`, за замовчуванням `.oberih/durable`) і після перезапуску процесу повертається без виконання. Зберігаються дані (числа, рядки, списки, Map, struct…), не функції. У пісочниці потрібні `--allow-read`/`--allow-write` на цю теку.", "durable"),
        e!("traced",            "traced",                            "Кожен виклик пише у лог події `trace`: `start`, `retry`, `hedge`, `fallback`, `cache-hit`, `idempotent-replay`, `durable-replay`, `ok`/`err`/`fail` із часом у мс. Формат і рівень — як у решти логів (`OBERIH_LOG_FORMAT`, `OBERIH_LOG_LEVEL`).", "traced"),
        e!("budget",            "budget(tokens: N, cost: N)",        "Бюджет на ВЕСЬ виклик (усі повтори й вкладені виклики). Списується `chargeBudget`; коли не вистачає — виклик іде у fallback без повторів.", "budget(tokens: 5000, cost: 0.5)"),
        e!("emergencyFallback", "emergencyFallback(value)",          "Аварійне значення, коли навіть fallback недоступний.", "emergencyFallback(0)"),
        e!("timeout",           "timeout(N(ms|s|m))",                "Таймаут окремої спроби (на відміну від deadline — загального бюджету часу).", "timeout(200ms)"),
    ]},
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_documented_names_are_real_builtins() {
        // Методи (Regex.test, і т.п.) і модифікатори стійкості — не вільні
        // функції, is_builtin їх не знає; перевіряємо решту.
        for section in SECTIONS {
            if section.title.starts_with("Методи") || section.title.starts_with("Модифікатори") {
                continue;
            }
            for entry in section.entries {
                assert!(
                    crate::stdlib::is_builtin(entry.name),
                    "задокументовано '{}', але is_builtin() каже, що такої функції немає — \
                     перейменували чи видалили builtin і забули docs_data.rs?",
                    entry.name
                );
            }
        }
    }

    #[test]
    fn no_duplicate_names_within_a_section() {
        for section in SECTIONS {
            let mut seen = std::collections::HashSet::new();
            for entry in section.entries {
                assert!(seen.insert(entry.name), "дублікат '{}' у секції '{}'", entry.name, section.title);
            }
        }
    }
}
