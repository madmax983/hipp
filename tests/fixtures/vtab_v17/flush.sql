-- Pending terms flushed by another database's statement.
-- Cases end at a line `--`; a statement a line.
--
create virtual table f using fts4(a)
insert into f values('a'),('b')
begin
insert into f values('c')
create temp table z(a)
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into z values(1)
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into z values(1),(2)
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into z select 1 union select 2
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into z select 1 union select 2
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
create index temp.i on z(a)
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
drop table z
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
create temp view q as select 1
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
create temp table y as select 1
select hex(root) from f_segdir
--
create virtual table f using fts4(a)
create temp table z(a)
insert into f values('a'),('b')
begin
insert into f values('c')
alter table z rename to y
select hex(root) from f_segdir
--
attach ':memory:' as aux
create virtual table f using fts4(a)
create table aux.z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
create table aux.y(a)
select hex(root) from f_segdir
--
attach ':memory:' as aux
create virtual table f using fts4(a)
create table aux.z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into aux.z values(1),(2)
select hex(root) from f_segdir
--
attach ':memory:' as aux
create virtual table aux.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
insert into z values(1),(2)
select hex(root) from f_segdir
--
attach ':memory:' as aux
create virtual table aux.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
create table y(a)
select hex(root) from f_segdir
--
create virtual table temp.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
create table y(a)
select hex(root) from f_segdir
--
create virtual table temp.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
savepoint s
select hex(root) from f_segdir
--
create virtual table temp.f using fts5(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
savepoint s
insert into f values('d')
rollback to s
select rowid from f
commit
select rowid from f
select hex(block) from f_data
--
create virtual table f using fts5(a)
create temp table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
create temp table y(a)
insert into z values(1),(2)
insert into f values('q')
commit
select hex(block) from f_data
--
create virtual table f using fts4(a)
create temp table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
select last_insert_rowid(), total_changes()
create temp table y(a)
select last_insert_rowid(), total_changes(), changes()
insert into f values('d')
insert into z values(1),(2)
select last_insert_rowid(), total_changes(),changes()
insert into f values('e')
update z set a=a+5
select last_insert_rowid(), total_changes(),changes()
commit
select last_insert_rowid(), total_changes(),changes()
--
create virtual table temp.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
select last_insert_rowid(), total_changes()
create table y(a)
select last_insert_rowid(), total_changes(), changes()
insert into f values('d')
insert into z values(1),(2)
select last_insert_rowid(), total_changes(),changes()
insert into f values('e')
update z set a=a+5
select last_insert_rowid(), total_changes(),changes()
commit
select last_insert_rowid(), total_changes(),changes()
--
create virtual table temp.f using fts4(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
savepoint q
select last_insert_rowid(), total_changes()
insert into f values('d')
savepoint r
insert into f values('e')
rollback to r
release q
commit
select last_insert_rowid(), total_changes()
select hex(root) from f_segdir
--
create virtual table temp.f using fts4(a)
insert into f values('a'),('b')
begin
insert into f values('c')
select last_insert_rowid(), total_changes(), changes()
commit
select last_insert_rowid(), total_changes(), changes()
--
attach ':memory:' as aux
create virtual table aux.f using fts4(a)
insert into f values('a'),('b')
begin
insert into f values('c')
select last_insert_rowid(), total_changes(), changes()
savepoint a
select last_insert_rowid(), total_changes(), changes()
insert into f values('d')
commit
select last_insert_rowid(), total_changes(), changes()
--
create virtual table temp.f using fts5(a)
create table z(a unique)
insert into f values('a'),('b')
begin
insert into f values('c')
savepoint q
select last_insert_rowid(), total_changes()
insert into f values('d')
insert into z values(7),(8)
select last_insert_rowid(), total_changes()
insert into f values('e')
create table k(a)
select last_insert_rowid(), total_changes()
commit
select last_insert_rowid(), total_changes()
select id,hex(block) from f_data
