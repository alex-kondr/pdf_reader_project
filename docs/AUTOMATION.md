# Інструкція для агента: як автоматизатору знати, відкрито документ чи вже закрито

Ти пишеш або правиш програму-автоматизатор, яка відкриває документи у «PDF Майстерні» (`pdf_workstation.exe`, Windows) і має чекати, доки людина закінчить з документом. Цього файлу досить: код самої «PDF Майстерні» читати не треба. Повний перелік подій і команд - у [IPC.md](IPC.md).

## Головне

1. «PDF Майстерня» сама повідомляє про стан документа через канал Windows `\\.\pipe\PdfWorkstationIPC`. **Не** визначай стан за заголовком вікна, за процесом чи за тим, чи зайнято файл.
2. **Документ відкрито** - подія `DOCUMENT_READY` з його `doc_id`.
3. **Документ закрито, можна продовжувати** - подія `DOCUMENT_CLOSED` з тим самим `doc_id`. Вона приходить уже після того, як файл звільнено: його можна переносити, перейменовувати, видаляти.
4. Далі працюй із файлом `final_path` з події `DOCUMENT_CLOSED`, а не з початковим шляхом: людина могла зберегти документ в іншому місці.
5. Процес програми після закриття документа зазвичай живе далі. Кінець процесу - не ознака закриття документа.

## Канал

- JSON Lines, UTF-8: один об'єкт JSON на рядок, у кінці `\n`.
- Рядок із полем `event` - подія, її отримують усі клієнти. Рядок із полем `reply` - відповідь на твою команду.
- Канал доступний лише тому самому користувачеві Windows. Служба під іншим обліковим записом до нього не підключиться.
- Ім'я каналу можна змінити полем `pipe_name` у файлі `%APPDATA%\PdfWorkstation\settings.json` (у переносній версії - `user_data\settings.json` поруч із програмою). Зроби його налаштуванням автоматизатора, типове значення - `PdfWorkstationIPC`.
- **Два з'єднання:** одне лише читає події, друге надсилає команди й читає відповіді на них. Через один звичайний (синхронний) дескриптор не можна водночас читати й писати: Windows затримає запис, доки не закінчиться читання.
- Події читай безперервно, в окремому потоці. Клієнта, який довго не читає, програма від'єднує.
- Подій, надісланих до підключення, канал не повторює.

## Порядок дій

1. Підключись до каналу. Якщо його немає - запусти `pdf_workstation.exe` **без файлу** і повторюй спроби до 15 с. Типове місце програми: `%LOCALAPPDATA%\Programs\PdfWorkstation\pdf_workstation.exe`.
2. Відкрий з'єднання подій і почни його читати, і лише потім - з'єднання команд.
3. Перевір через `GET_OPEN_DOCUMENTS`, чи файл уже не відкрито (див. нижче), і надішли `{"cmd":"OPEN_FILE","path":"C:\\повний\\шлях.pdf","id":1}`. Відповідь: `{"reply":"OPEN_FILE","ok":true,"id":1,"doc_id":"9f3a01c2","pid":8420}`.
4. Чекай на подію з цим `doc_id`:
   - `DOCUMENT_READY` - відкрито;
   - `DOCUMENT_OPEN_FAILED` - не відкрився, файл вільний, причина в `reason`: `cannot_open`, `unsupported_type`, `cancelled` (людина відмовилася);
   - `DOCUMENT_CLOSED` - закрили раніше, ніж показалася перша сторінка.
5. Після `DOCUMENT_READY` чекай на `DOCUMENT_CLOSED` **без обмеження часу**: людина може працювати з документом годинами.
6. Отримав `DOCUMENT_CLOSED` - продовжуй свої дії з `final_path`.

Приклад подій:

```json
{"event":"DOCUMENT_OPENING","ts":1798459200000,"pid":8420,"doc_id":"9f3a01c2","path":"C:\\Docs\\in.pdf"}
{"event":"DOCUMENT_READY","ts":1798459200150,"pid":8420,"doc_id":"9f3a01c2","path":"C:\\Docs\\in.pdf","hwnd":1314542,"pages":4,"visible":true,"is_a6":false,"kep_verified":false,"has_report_page":false}
{"event":"DOCUMENT_CLOSED","ts":1798459260000,"pid":8420,"doc_id":"9f3a01c2","path":"C:\\Docs\\in.pdf","final_path":"C:\\Docs\\in.pdf","file_unlocked":true}
```

Чому `OPEN_FILE`, а не запуск `pdf_workstation.exe файл.pdf`: відповідь одразу дає `doc_id`, подій не можна проґавити, а документ формату А6 не викликає запитання «Відразу роздрукувати?».

## Що врахувати

- **Подія може випередити відповідь.** `DOCUMENT_OPENING`, а часом і `DOCUMENT_READY`, приходять раніше за відповідь на `OPEN_FILE`. Складай усі події в журнал і шукай потрібну в ньому, а не лише серед нових.
- **Документ уже відкрито.** Перед `OPEN_FILE` надішли `{"cmd":"GET_OPEN_DOCUMENTS"}` і пошукай файл за `path`. Якщо він там є, візьми його `doc_id` і одразу чекай на `DOCUMENT_CLOSED`. Без цієї перевірки у вкладках прийде `doc_id` наявної вкладки, але жодної нової події, а в режимі окремих вікон той самий файл відкриється вдруге і лишиться зайнятим після закриття першого вікна.
- **`GET_OPEN_DOCUMENTS` не показує документів, які ще відкриваються** (наприклад, чекають на пароль). Відсутність у списку означає «закрито» лише для документа, який раніше вже був відкритий.
- **Режим окремих вікон.** Якщо в програмі ввімкнено «кожен документ в окремому вікні», у відповіді на `OPEN_FILE` може бути лише `pid`, без `doc_id`. Тоді візьми `doc_id` з події `DOCUMENT_OPENING` з цим `pid`.
- **З'єднання обірвалося.** Підключися знову (спроби протягом кількох секунд) і виклич `GET_OPEN_DOCUMENTS`: поки зв'язку не було, події губилися. Якщо канал не з'явився, програму закрито або вона завершилася аварійно, отже, і документ закрито. У цьому випадку `final_path` невідомий: перевір, чи звільнився початковий файл.
- **Оновлення програми.** Коли людина натискає «Перезапустити», приходить `DOCUMENT_CLOSED`, канал на кілька секунд зникає, а потім той самий файл відкривається з новим `doc_id`. Якщо для автоматизатора це важливо, після `DOCUMENT_CLOSED` зачекай 5 с і перевір через `GET_OPEN_DOCUMENTS`, чи немає там документа з таким самим `path`.
- **Довге відкриття - не помилка.** Документ під паролем чекає на людину, файл Word перетворюється кілька секунд, підписаний файл чекає на перевірку підпису. Не вважай документ невідкритим лише через час.
- **Закриття може затриматися.** Якщо документ ще друкується або зберігається у Word, `DOCUMENT_CLOSED` прийде після завершення цієї роботи.
- **Файл ще не звільнено іншою програмою.** `DOCUMENT_CLOSED` гарантує, що файл не тримає «PDF Майстерня», але його може перевіряти антивірус. Перенесення чи видалення повторюй кілька разів із паузою 0,2-0,5 с.
- Шляхи порівнюй без урахування регістру. Невідомі поля й події пропускай: перелік може розширюватися.

## Закрити документ з автоматизатора

`{"cmd":"CLOSE_DOCUMENT","doc_id":"9f3a01c2"}`. Відповідь `ok: true` означає лише «запит прийнято». Закрито тоді, коли прийшла подія `DOCUMENT_CLOSED`.

Якщо в документі є незбережені зміни (`is_dirty: true` у `GET_OPEN_DOCUMENTS`), програма спитає людину, і та може відмовитися: тоді події не буде. **Не** завершуй процес примусово: зміни буде втрачено.

## Готовий клієнт (Python 3.8+, без сторонніх бібліотек)

Іншою мовою роби так само: потік читання подій, журнал подій, окреме з'єднання для команд. У .NET це два `NamedPipeClientStream(".", "PdfWorkstationIPC", PipeDirection.InOut)`.

```python
import json
import os
import subprocess
import threading
import time

EXE = os.path.expandvars(r"%LOCALAPPDATA%\Programs\PdfWorkstation\pdf_workstation.exe")


class PdfWorkstation:
    """Відкриває документи й чекає, доки людина їх закриє."""

    def __init__(self, exe=EXE, pipe="PdfWorkstationIPC"):
        self.exe, self.address = exe, r"\\.\pipe" + "\\" + pipe
        self.events = []  # журнал: подія може прийти раніше, ніж на неї почнуть чекати
        self.changed = threading.Condition()
        self.connected = False
        self.gone = False  # програму закрито

    def _connect(self, seconds):
        deadline = time.monotonic() + seconds
        while True:
            try:
                return open(self.address, "r+b", buffering=0)
            except OSError:  # каналу немає або він саме зайнятий
                if time.monotonic() > deadline:
                    return None
                time.sleep(0.05)

    def start(self):
        """Підключається до програми, а якщо її не запущено - запускає."""
        pipe = self._connect(0.3)
        if pipe is None:
            subprocess.Popen([self.exe])
            pipe = self._connect(15)
        if pipe is None:
            raise RuntimeError("PDF Майстерня не відповідає")
        with self.changed:
            self.connected, self.gone = True, False
        threading.Thread(target=self._listen, args=(pipe,), daemon=True).start()

    def _listen(self, pipe):
        while pipe is not None:
            try:
                with pipe:
                    for line in self._lines(pipe):
                        message = json.loads(line)
                        if "event" in message:
                            with self.changed:
                                self.events.append(message)
                                self.changed.notify_all()
            except OSError:
                pass
            with self.changed:
                self.connected = False
            pipe = self._connect(5)
            with self.changed:
                self.connected, self.gone = pipe is not None, pipe is None
                self.changed.notify_all()

    @staticmethod
    def _lines(pipe):
        rest = b""
        while True:
            chunk = pipe.read(65536)
            if not chunk:
                return
            *lines, rest = (rest + chunk).split(b"\n")
            yield from (line for line in lines if line.strip())

    def command(self, **message):
        """Одна команда в окремому з'єднанні; повертає відповідь."""
        pipe = self._connect(5)
        if pipe is None:
            raise RuntimeError("PDF Майстерня не відповідає")
        with pipe:
            pipe.write((json.dumps(message) + "\n").encode("utf-8"))
            for line in self._lines(pipe):
                reply = json.loads(line)
                if "reply" in reply:  # решта рядків - події, їх читає _listen
                    if not reply["ok"]:
                        raise RuntimeError(reply["error"])
                    return reply
        raise RuntimeError("з'єднання обірвалося")

    def is_open(self, doc_id):
        return any(d["doc_id"] == doc_id for d in self.command(cmd="GET_OPEN_DOCUMENTS")["documents"])

    def _find(self, names, **fields):
        for event in self.events:
            if event["event"] in names and all(event.get(k) == v for k, v in fields.items()):
                return event
        return None

    def open(self, path):
        """Відкриває файл і чекає, доки він з'явиться на екрані. Повертає doc_id."""
        path = os.path.abspath(path)
        for document in self.command(cmd="GET_OPEN_DOCUMENTS")["documents"]:
            if os.path.normcase(document["path"]) == os.path.normcase(path):
                self.command(cmd="ACTIVATE")
                return document["doc_id"]  # уже відкрито
        reply = self.command(cmd="OPEN_FILE", path=path)
        doc_id = reply.get("doc_id")
        if doc_id is None:  # режим окремих вікон: документ відкриває новий процес
            with self.changed:
                self.changed.wait_for(lambda: self.gone or self._find(["DOCUMENT_OPENING"], pid=reply["pid"]))
                if self.gone:
                    raise RuntimeError("PDF Майстерню закрито")
                doc_id = self._find(["DOCUMENT_OPENING"], pid=reply["pid"])["doc_id"]
        elif self.is_open(doc_id):  # відкрився швидше, ніж прийшла відповідь
            return doc_id
        finals = ["DOCUMENT_READY", "DOCUMENT_CLOSED", "DOCUMENT_OPEN_FAILED"]
        with self.changed:
            self.changed.wait_for(lambda: self.gone or self._find(finals, doc_id=doc_id))
            event = self._find(finals, doc_id=doc_id)
        if event is None:
            raise RuntimeError("PDF Майстерню закрито")
        if event["event"] == "DOCUMENT_OPEN_FAILED":
            raise RuntimeError("документ не відкрито: " + event["reason"])
        return doc_id

    def wait_closed(self, doc_id):
        """Чекає на закриття без обмеження часу. Повертає подію або None, якщо зв'язок обірвався і final_path невідомий."""
        while True:
            with self.changed:
                self.changed.wait_for(lambda: self.gone or self._find(["DOCUMENT_CLOSED"], doc_id=doc_id), timeout=5)
                event = self._find(["DOCUMENT_CLOSED"], doc_id=doc_id)
                if event or self.gone:
                    return event
                connected = self.connected
            # Поки зв'язку не було, подія могла загубитися.
            try:
                if connected and not self.is_open(doc_id):
                    time.sleep(0.5)  # подія може бути вже в дорозі
                    with self.changed:
                        return self._find(["DOCUMENT_CLOSED"], doc_id=doc_id)
            except RuntimeError:
                pass  # програма саме закривається: далі це покаже self.gone


if __name__ == "__main__":
    import sys

    app = PdfWorkstation()
    app.start()
    document = app.open(sys.argv[1])
    print("відкрито", document)
    closed = app.wait_closed(document)
    print("закрито", closed["final_path"] if closed else "(місце файлу невідоме)")
    # тут автоматизатор продовжує свої дії
```

## Як перевірити свою роботу

1. Програму не запущено, відкрити PDF: автоматизатор запускає її сам і бачить `DOCUMENT_READY`.
2. Закрити вкладку (`Ctrl+W`): автоматизатор іде далі, а файл можна одразу перейменувати.
3. Відкрити файл, який уже відкрито: автоматизатор не зависає в очікуванні `DOCUMENT_READY`.
4. Закрити все вікно хрестиком: автоматизатор іде далі.
5. Повернути сторінку, закрити документ і зберегти зміни: шлях береться з `final_path`.
6. Завершити процес у Диспетчері завдань: автоматизатор не чекає вічно.
