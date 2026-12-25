-- PRAGMA integrity_check of virtual tables; damaged ones.
-- Cases end at a line `--`; a statement a line.
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4)
pragma integrity_check
pragma writable_schema=on
update r_rowid set nodeno=9 where rowid=1
pragma integrity_check
pragma quick_check
pragma integrity_check(r)
pragma integrity_check(r_node)
pragma integrity_check(1)
delete from r_node
pragma integrity_check
--
create virtual table f using fts5(a)
insert into f values('x y'),('z')
create virtual table r using rtree(id,x0,x1)
create virtual table g using fts4(a)
create table t(a not null)
pragma writable_schema=on
update f_content set c0='q' where id=1
insert into r_parent values(5,5)
insert into g_content values(4,'z')
pragma integrity_check
pragma quick_check
pragma integrity_check(f)
pragma integrity_check(2)
--
create virtual table f using fts5(a)
insert into f values('x y'),('z')
pragma writable_schema=on
insert into f_docsize values(7,x'01')
pragma integrity_check
insert into f(f) values('integrity-check')
--
create table t(a)
create virtual table f using fts5(a, content=t)
insert into f(rowid,a) values(1,'x')
pragma integrity_check
insert into f(f,rank) values('integrity-check',1)
--
create virtual table f using fts5(a)
begin
insert into f values('x y'),('z')
pragma integrity_check
insert into f values('w')
commit
pragma integrity_check
select rowid from f('w')
select hex(block) from f_data
--
create virtual table temp.f using fts5(a)
insert into f values('x y'),('z')
attach ':memory:' as aux
create virtual table aux.r using rtree(id,a,b)
insert into aux.r values(1,1,1)
pragma integrity_check
pragma writable_schema=on
delete from aux.r_rowid
update temp.f_content set c0='m'
pragma integrity_check
pragma temp.integrity_check
pragma aux.integrity_check
--
create virtual table f using fts5(a, locale=1)
insert into f values(fts5_locale('en','a b'))
pragma integrity_check
