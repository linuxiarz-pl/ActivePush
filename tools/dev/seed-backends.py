#!/usr/bin/env python3
"""Create the folders, events, task and contact that tests/e2e.rs expects in the throw-away
backends of test-backends.sh. Can be run repeatedly."""
import base64
import imaplib
import urllib.error
import urllib.request

USER, PASSWORD = "jan@test.local", "Test-Password-123"
DAV = f"http://127.0.0.1:15232/{USER}"
AUTH = "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()


def dav(method, path, body, ctype):
    req = urllib.request.Request(DAV + path, body.encode(), {"Authorization": AUTH, "Content-Type": ctype}, method=method)
    try:
        urllib.request.urlopen(req).read()
    except urllib.error.HTTPError as e:
        if e.code not in (405, 409):  # collection exists already
            raise


def ical(*lines):
    return "\r\n".join(["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//ActivePush//seed//EN", *lines, "END:VCALENDAR", ""])


imap = imaplib.IMAP4("127.0.0.1", 11143)
imap.login(USER, PASSWORD)
for folder in ("Projekty", "Projekty/Alfa"):
    imap.create(folder)
imap.logout()

dav("MKCALENDAR", "/kalendarz/", """<?xml version="1.0"?><c:mkcalendar xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
<d:set><d:prop><d:displayname>Kalendarz</d:displayname><c:supported-calendar-component-set><c:comp name="VEVENT"/>
<c:comp name="VTODO"/></c:supported-calendar-component-set></d:prop></d:set></c:mkcalendar>""", "application/xml")
dav("MKCOL", "/book/", """<?xml version="1.0"?><d:mkcol xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:set><d:prop>
<d:resourcetype><d:collection/><c:addressbook/></d:resourcetype><d:displayname>Kontakty</d:displayname></d:prop></d:set></d:mkcol>""", "application/xml")
dav("PUT", "/kalendarz/team1.ics", ical(
    "BEGIN:VEVENT", "UID:team1", "DTSTAMP:20261101T000000Z", "DTSTART;TZID=Europe/Warsaw:20261102T090000",
    "DTEND;TZID=Europe/Warsaw:20261102T100000", "RRULE:FREQ=WEEKLY;BYDAY=MO", "SUMMARY:Spotkanie zespołu",
    "BEGIN:VALARM", "ACTION:DISPLAY", "DESCRIPTION:x", "TRIGGER:-PT15M", "END:VALARM", "END:VEVENT"), "text/calendar; charset=utf-8")
dav("PUT", "/kalendarz/allday.ics", ical(
    "BEGIN:VEVENT", "UID:allday", "DTSTAMP:20261101T000000Z", "DTSTART;VALUE=DATE:20261224",
    "DTEND;VALUE=DATE:20261225", "SUMMARY:Wigilia", "END:VEVENT"), "text/calendar; charset=utf-8")
dav("PUT", "/kalendarz/milk.ics", ical(
    "BEGIN:VTODO", "UID:milk", "DTSTAMP:20261101T000000Z", "SUMMARY:Kupić mleko", "STATUS:NEEDS-ACTION", "END:VTODO"),
    "text/calendar; charset=utf-8")
dav("PUT", "/book/anna.vcf", "\r\n".join([
    "BEGIN:VCARD", "VERSION:3.0", "UID:anna", "FN:Anna Nowak", "N:Nowak;Anna;;;", "EMAIL;TYPE=WORK:anna@test.local",
    "TEL;TYPE=CELL:+48 600 100 200", "TITLE:Specjalista", "END:VCARD", ""]), "text/vcard; charset=utf-8")
print("seeded")
