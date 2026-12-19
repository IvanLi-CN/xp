'use strict';
'require view';
'require dom';
'require uci';

return view.extend({
	load: function() {
		return uci.load('xp-client');
	},
	render: function() {
		var listen = uci.get('xp-client', 'main', 'listen') || '127.0.0.1:6170';
		var port = listen.slice(listen.lastIndexOf(':') + 1) || '6170';
		var url = 'http://' + window.location.hostname + ':' + port + '/';
		return E('div', {}, [
			E('p', {}, [
				_('The client UI keeps its own token login:'),
				' ',
				E('a', { href: url, target: '_blank', rel: 'noopener' }, url)
			]),
			E('p', { class: 'cbi-section-descr' }, [
				_('Open the link in a new tab: the page is served on its own port and sends'),
				' ',
				_('frame-ancestors none, so it cannot be embedded here. If the address is'),
				' ',
				_('wrong, edit the listen option in /etc/config/xp-client.')
			])
		]);
	},
	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
