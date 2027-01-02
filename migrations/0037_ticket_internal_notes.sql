-- A note among the team: the ticket's client never sees it and gets no mail about it.
ALTER TABLE ticket_messages ADD COLUMN internal INTEGER NOT NULL DEFAULT 0;
