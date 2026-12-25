# Pages in the browser

A Flux program can be a web page. The page is a reactive value: events change the program's data, the page follows, and the browser shows what is different. There is no HTML or JavaScript to write.

## A counter

```flux
import web { Element, column, row, heading, button }

event Add(amount: Int)

let mut count = 0

on Add(amount) {
    count += amount
}

derived title = heading(1, "Count: {count}")

derived buttons = row([button("-", Add(-1)), button("+", Add(1))])

derived page: Element = column([title, buttons])
```

Pages run on a file of their own, `flux_web.wasm`. Build it once, in the folder with Flux's sources:

```bash
rustup target add wasm32-unknown-unknown
scripts/build-web.sh
```

Save the program as `counter.fl` and run `flux serve counter.fl`. The page is at `http://127.0.0.1:8000`; load it again after an edit. [`flux build`](./tools.md#flux-build) makes a folder to put on a server.

`page`, in the main file, is what the browser shows. It is an `Element`, made by calling functions and holding other elements. What `row` and `column` do is only to place elements side by side or one under another.

The names come from the library module `web`. A program that does not import it knows nothing of pages.

## Actions

`Add(1)` in `button("+", Add(1))` is an **action**: an event with its values, to be sent later, here when the button is pressed. Its type is `Action`. Making one sends nothing, so a derived value may do it. To send the event now, write `emit Add(1)`.

A text field gives a value that is not known yet. So `input` takes an event without its last value, a `String`: that is a `TextAction`.

```flux
import web { Element, column, text, input, checkbox }

event Named(value: String)

event Loud

let mut name = "world"

let mut loud = false

on Named(value) {
    name = value
}

on Loud {
    loud = !loud
}

derived greeting = if loud { "HELLO, {name.to_upper()}!" } else { "Hello, {name}." }

derived page: Element = column([input(name, Named()), checkbox(loud, Loud()), text(greeting)])
```

Each change of the field sends `Named` with the new text. If the event has other values, give them: with `event Edit(row: Int, value: String)`, write `input(title, Edit(3))`.

A field shows what the program says, always. If `on Named` did not change `name`, the letter just typed would go away. This is how a program accepts only digits, or empties a field after use. A checkbox is the same: `on Loud` must change `loud`.

## Lists

A row of a list is often a [component](./reactive.md) with a `view`:

```flux
import web { Element, column, row, element, input, checkbox, button }

event Typed(value: String)

event Add

event Remove(id: Int)

live fn Item(number: Int, title: String) {
    pub let id = number
    let mut done = false
    event Toggle

    on Toggle {
        done = !done
    }

    derived label = if done { "Done: {title}" } else { title }
    derived box = checkbox(done, Toggle())
    pub derived view: Element = row([box, button(label, Remove(id))]).key("{id}")
}

let mut draft = ""

let mut next_id = 1

let mut items: [Item] = []

on Typed(value) {
    draft = value
}

on Add {
    items.push(Item(next_id, draft))
    next_id += 1
    draft = ""
}

on Remove(id) {
    items = items.filter(|item| item.id != id)
}

derived add = button("Add", Add()).attribute("type", "submit")

derived form = element("form", [input(draft, Typed()), add])

derived page: Element = column([form, column(items.map(|item| item.view))])
```

- `Toggle()` is the component's own event, so it goes to the instance that made the action. Once that instance is gone, the action does nothing.
- `.key("{id}")` names the row. When rows come, go, or change places, each keeps its focus, cursor, and place on the page. Without keys, rows are matched by position.
- In a `form`, Enter presses the button of type `submit`. The page is not loaded again unless the form has an `action` attribute.

A larger list, with renaming and filters, is in `flux_web/programs/pages/todo.fl`.

## Other elements

`element(tag, children)` makes any element of HTML that cannot run code, and `.attribute(name, value)` sets an attribute. `.on_click(action)` and `.on_input(action)` make it send events:

```flux
import web { Element, column, element, text }

event Note(value: String)

let mut note = "Two\nlines"

on Note(value) {
    note = value
}

derived area = element("textarea", []).attribute("value", note).on_input(Note())

derived page: Element = column([area, text("{note.len()} characters")])
```

`value` and `checked` are what the field shows now, not only at the start. This also holds for `select`, whose `value` is that of the chosen `option`.

Text is always shown as text: a visitor who types `<b>` sees `<b>`. The full list of functions, and what a page may not contain, is in [Tools](./tools.md#the-web-module).

## Style

Put `style.css` beside the program. `.class("name")` gives an element a class; `row` and `column` have the classes `row` and `column`. For your own `index.html`, see [`flux build`](./tools.md#flux-build).

## Testing a page

Under `flux run` and `flux test` a page is a value like any other. Compare it, without a browser:

```flux
import testing { assert_eq }

import web { Element, button }

event Add

let mut count = 0

on Add {
    count += 1
}

fn counter(n: Int) -> Element {
    button("Pressed {n} times", Add())
}

derived page: Element = counter(count)

act fn main() {
    assert_eq(page, counter(0))
    emit Add()
    assert_eq(page, counter(1))
}
```

## What is not there

Pages cannot send requests to a server, have several addresses, or keep data after they close. Programs have no `fs`, `process`, or `env` in a browser (see [Tools](./tools.md#flux-check)). A runtime error stops the program: the page stays as it was, with the message above it.
