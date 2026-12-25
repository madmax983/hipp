-- total_changes(), changes() and last_insert_rowid() after writes.
-- Cases end at a line `--`; a statement a line.
--
create virtual table f using fts5(a)
insert into f values('a'),('b')
select total_changes(),last_insert_rowid(),changes()
begin
insert into f values('c')
select total_changes()
commit
select total_changes(),last_insert_rowid(),changes()
--
create virtual table f using rtree(a,b,c)
insert into f values(1,1,1),(2,1,1)
select total_changes()
--
create virtual table temp.f using fts5(a)
insert into f values('a'),('b')
select total_changes(),last_insert_rowid(),changes()

--
CREATE VIRTUAL TABLE main.f USING fts5(a, columnsize=0)
BEGIN
INSERT INTO f(rowid, a) VALUES(5, 'x y')
select total_changes(),hex(block) from f_data where id=1
INSERT INTO f(f, rowid, a) VALUES('delete', 4, 'aa b')
select total_changes(),hex(block) from f_data where id=1
INSERT INTO f(rowid, a) VALUES(2, 'x y z')
select total_changes(),hex(block) from f_data where id=1
INSERT INTO f(rowid, a) VALUES(3, 'x y z')
select total_changes(),hex(block) from f_data where id=1
commit
select total_changes(),id,hex(block) from f_data 
--
CREATE VIRTUAL TABLE main.f USING fts5(a)
BEGIN
INSERT INTO f(rowid, a) VALUES(5, 'x y')
INSERT INTO f(f, rowid, a) VALUES('delete', 4, 'aa b')
INSERT INTO f(rowid, a) VALUES(2, 'x y z')
select total_changes(),hex(block) from f_data where id=1
commit
select total_changes(),id,hex(block) from f_data 
--
CREATE VIRTUAL TABLE main.f USING fts5(a)
BEGIN
INSERT INTO f(rowid, a) VALUES(5, 'x y')
INSERT INTO f(rowid, a) VALUES(5, 'x y')
INSERT INTO f(rowid, a) VALUES(2, 'x y z')
select total_changes(),hex(block) from f_data where id=1
commit
select total_changes(),id,hex(block) from f_data 
--
CREATE VIRTUAL TABLE main.f USING fts5(a)
BEGIN
INSERT INTO f(rowid, a) VALUES(5, 'x y')
INSERT INTO f(f, rowid, a) VALUES('delete', 4, 'aa b')
INSERT INTO f(rowid, a) VALUES(9, 'x y z')
select total_changes(),hex(block) from f_data where id=1
commit
select total_changes(),id,hex(block) from f_data 
