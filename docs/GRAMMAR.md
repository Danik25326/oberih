# Граматика Oberih

Записана за реальним парсером (`src/parser/mod.rs`) і лексером (`src/lexer/mod.rs`). EBNF: `[ ]` — необов'язкове,
`{ }` — повтор, `|` — вибір. Роздільників інструкцій немає: інструкція закінчується там, де вираз не можна продовжити.
Коментарі — `// до кінця рядка`.

## Лексика

```
ident     = (letter | "_") { letter | digit | "_" } ;
number    = [ "-" ] digit { digit } [ "." digit { digit } ] ;   (* "-" входить у число лише на початку виразу *)
string    = '"' { char | "\n" | "\t" | "\r" | '\"' | "\\" } '"' ;
keywords  = fn resilient private struct enum let return break continue if else while for in match
            import spawn true false Ok Err ;
operators = + - * / % == != < > <= >= && || ! & | ^ ~ << >> = += -= *= /= %= -> => ? . , : ;
```

Правило мінуса: `-` одразу після операнда (число, рядок, ім'я, `)`, `]`, `?`) на тому ж рядку — бінарне віднімання;
в інших місцях `-` перед цифрою — знак числа, перед іншим виразом — унарне мінус.
`>>` розпізнається парсером як два сусідні `>` (щоб працювали вкладені дженерики).

## Програма

```
program   = { item } ;
item      = import | struct | enum | fn ;
import    = "import" string ;
struct    = [ "private" ] "struct" ident [ type_params ] "{" { ident ":" type [ "," ] } "}" ;
enum      = "enum" ident "{" { ident [ "(" type { "," type } ")" ] [ "," ] } "}" ;
fn        = [ "private" | "resilient" ] "fn" ident [ "." ident ] [ type_params ]
            "(" [ param { "," param } ] ")" [ "->" type ] { modifier } block ;
param     = ident ":" type ;
type_params = "<" ident { "," ident } ">" ;
type      = ident [ "<" type { "," type } ">" ] | "fn" "(" [ type { "," type } ] ")" "->" type ;
```

Метод: `fn Тип.метод(self: Тип, ...)`. Модифікатори стійкості (`deadline`, `timeout`, `retries`, `retryBudget`,
`fallback`, `emergencyFallback`, `cache`, `idempotent`, `hedging`, `durable`, `traced`, `budget`, `circuitBreaker`,
`rateLimit`, `bulkhead`) описані в README.

## Інструкції

```
block     = "{" { stmt } "}" ;
stmt      = let | return | break | continue | if | while | for | assign_or_expr ;
let       = "let" ident [ ":" type ] "=" expr ;
return    = "return" [ expr ] ;            (* без виразу — лише перед "}" ; повертає nil *)
break     = "break" ;  continue = "continue" ;   (* лише в циклі; не в гілці match *)
if        = "if" "(" expr ")" block [ "else" ( if | block ) ] ;
while     = "while" "(" expr ")" block ;
for       = "for" "(" ident "in" expr ")" block ;
assign_or_expr = expr [ ( "=" | "+=" | "-=" | "*=" | "/=" | "%=" ) expr ] ;
```

`x op= e` — це `x = x op e`; ціль обчислюється двічі.

## Вирази (від найнижчого пріоритету)

```
expr      = or ;
or        = and { "||" and } ;
and       = cmp { "&&" cmp } ;
cmp       = bit_or [ ( "==" | "!=" | "<" | ">" | "<=" | ">=" ) bit_or ] ;
bit_or    = bit_xor { "|" bit_xor } ;      bit_xor = bit_and { "^" bit_and } ;
bit_and   = shift { "&" shift } ;          shift   = add { ( "<<" | ">>" ) add } ;
add       = mul { ( "+" | "-" ) mul } ;    mul     = unary { ( "*" | "/" | "%" ) unary } ;
unary     = ( "!" | "-" | "~" ) unary | try ;
try       = postfix [ "?" ] ;
postfix   = primary { "." ident | "." ident "(" args ")" | "[" expr "]" | "(" args ")" } ;
args      = [ expr { "," expr } ] ;                 (* коми обов'язкові *)
primary   = number | string | "true" | "false" | "nil" | ident | "(" expr ")"
          | "[" [ expr { "," expr } ] "]"           (* елементи одного типу *)
          | "{" [ expr ":" expr { "," expr ":" expr } ] "}"
          | "Ok" "(" expr ")" | "Err" "(" expr ")"
          | "spawn" "(" ident [ "," args ] ")"
          | "fn" "(" [ ident { "," ident } ] ")" "=>" expr         (* лямбда *)
          | "match" expr "{" { pattern "=>" ( expr | block ) [ "," ] } "}"
          | "if" "(" expr ")" ... ;                                (* if-вираз *)
pattern   = "_" | number | string | "true" | "false" | ident
          | ident "(" subpat { "," subpat } ")" | "Ok" "(" subpat ")" | "Err" "(" subpat ")" ;
subpat    = ident (* зв'язування або варіант без даних *) | pattern ;
```

`%` — залишок з знаком діленого (`-7 % 3 == -1`), ділення на нуль — помилка.

## Семантичні правила, які перевіряє `check`

Типи аргументів і результату; усі шляхи функції з типом результату закінчуються `return`; `match` по enum/`Result` покриває
всі варіанти (або має `_`); не можна відкинути `Result` як окрему інструкцію; елементи списку одного типу; функція оголошена
один раз; невідомий метод struct; `break`/`continue` лише в циклі; вирази в `fallback`/`idempotent` бачать параметри.
